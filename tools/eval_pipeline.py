#!/usr/bin/env python3
"""Mozart automated evaluation & Jetson VRAM telemetry harness.

Supports two execution modes:
  --mode acoustic : Uploads test-suite WAVs to Jetson and plays them through
                    Jetson's speaker (dmix:CARD=Device,DEV=0 via 2-step live
                    hot-swap + mute on in direct mode) into Jetson's HK MIC
                    without restarting mozart.service, capturing
                    subtitles.jsonl/log deltas, status counters, ambient
                    interference flags, and 1 Hz VRAM telemetry.
  --mode loopback : Safely stops mozart.service (always restoring it in
                    finally/signal handlers), runs isolated snd-aloop passes
                    with MOZART_ASR_TURN_TRACE enabled, invokes
                    verify-language-run.py & analyze-turn-trace.py, and
                    optionally runs --vram-stress mode cycling.
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import inspect
import json
import math
import os
from pathlib import Path
import re
import shlex
import signal
import subprocess
import sys
import threading
import time
import unicodedata
from typing import Any

DEFAULT_MANIFEST = Path(__file__).resolve().parent / "test_suite_manifest.json"
DEFAULT_AUDIO_DIR = Path(__file__).resolve().parents[2] / "assets" / "20261206_test_suite"
DEFAULT_OUT_ROOT = Path(__file__).resolve().parents[2] / "assets" / "out"
DEFAULT_RUNTIME_DIR = "~/mozart-runtime"
DEFAULT_ASSETS_DIR = "~/mozart-assets"
DEFAULT_HTTP_PORT = 8080
DEFAULT_REMOTE_SUBTITLES_PATH = "~/.local/state/mozart/subtitles.jsonl"
DMIX_PLAYBACK_DEVICE = "dmix:CARD=Device,DEV=0"
VRAM_SAFE_THRESHOLD_MIB = 700.0
VRAM_STRESS_MODES = ("direct", "rvc", "broadcast", "direct", "rvc", "broadcast")
VERIFY_LANGUAGE_RUN_PATH = Path(__file__).resolve().parent / "verify-language-run.py"
INHERIT_CASE_KEYS = (
    "chunks",
    "voice",
    "rate",
    "language",
    "target_language",
    "reference_text",
    "expected_segments",
    "expected_segment_count",
    "expected_segment_range",
    "short_response",
)

UNFINISHED_TAILS_ZH = (
    "因为", "但是", "所以", "然后", "就是", "这个", "那个", "如果", "虽然",
    "而且", "或者", "还是", "其实", "觉得", "时候", "之后", "之前", "的话",
    "为了", "关于", "对于", "通过", "开始", "一直", "可能", "应该", "需要",
    "已经", "正在", "就是说", "怎么", "什么",
    "的", "着", "和", "跟", "把", "被", "给", "在", "对", "向", "从",
)
UNFINISHED_TAILS_EN = (
    "i think", "because", "and", "but", "so", "if", "when", "while",
    "the", "a", "an", "to", "of", "for", "with", "that", "which",
)

SSH_BASE_OPTS = [
    "-o", "BatchMode=yes",
    "-o", "ConnectTimeout=10",
    "-o", "ServerAliveInterval=5",
    "-o", "ServerAliveCountMax=3",
]

REMOTE_TELEMETRY_PY = r"""
import json, os, re, signal, subprocess, sys, time, urllib.error, urllib.request

port = int(sys.argv[1])
runtime_dir = os.path.expanduser(sys.argv[2])
ctl_bin = os.path.join(runtime_dir, "bin", "mozart-ctl")
cfg_path = os.path.join(runtime_dir, "mozart.toml")

PROC_NAMES = {
    "mozart-asr", "llama-server", "mozart-tts", "mozart-rvc",
    "mozart-pre", "mozart-enhance", "mozart-daemon", "mozart-bridge",
    "mozart-web-adapter",
}

latest_tegra = {"raw": None}
tegra_error = None
stop_flag = False

def on_sig(signum, frame):
    global stop_flag
    stop_flag = True

signal.signal(signal.SIGTERM, on_sig)
signal.signal(signal.SIGINT, on_sig)

tegra_proc = None
try:
    tegra_proc = subprocess.Popen(
        ["tegrastats", "--interval", "1000"],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        bufsize=1,
    )
    import threading
    def reader():
        assert tegra_proc.stdout is not None
        for line in tegra_proc.stdout:
            s = line.strip()
            if s:
                latest_tegra["raw"] = s
    t = threading.Thread(target=reader, daemon=True)
    t.start()
except OSError as exc:
    tegra_proc = None
    tegra_error = f"{type(exc).__name__}:{exc}"

def read_meminfo():
    out = {}
    with open("/proc/meminfo", encoding="utf-8") as fh:
        for line in fh:
            parts = line.split(":", 1)
            if len(parts) != 2:
                continue
            k = parts[0].strip()
            if k in ("MemTotal", "MemFree", "MemAvailable", "SwapTotal", "SwapFree", "Buffers", "Cached"):
                val = parts[1].strip().split()[0]
                out[k + "_kB"] = int(val)
    return out

def read_proc_rss():
    procs = {}
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        pdir = os.path.join("/proc", entry)
        try:
            with open(os.path.join(pdir, "comm"), encoding="utf-8") as fh:
                comm = fh.read().strip()
        except OSError:
            continue
        if comm not in PROC_NAMES:
            try:
                with open(os.path.join(pdir, "cmdline"), "rb") as fh:
                    cmd = fh.read().replace(b"\x00", b" ").decode("utf-8", errors="replace")
                matched = None
                for name in PROC_NAMES:
                    if name in cmd:
                        matched = name
                        break
                if not matched:
                    continue
                comm = matched
            except OSError:
                continue
        rss_kb = None
        hwm_kb = None
        anon_kb = None
        try:
            with open(os.path.join(pdir, "status"), encoding="utf-8") as fh:
                for line in fh:
                    if line.startswith("VmRSS:"):
                        rss_kb = int(line.split()[1])
                    elif line.startswith("VmHWM:"):
                        hwm_kb = int(line.split()[1])
                    elif line.startswith("RssAnon:"):
                        anon_kb = int(line.split()[1])
        except OSError:
            continue
        prev = procs.get(comm)
        if prev is None or (rss_kb or 0) > (prev.get("vm_rss_kb") or 0):
            procs[comm] = {
                "pid": int(entry),
                "vm_rss_kb": rss_kb,
                "vm_hwm_kb": hwm_kb,
                "rss_anon_kb": anon_kb,
            }
    return procs

def parse_tegra(raw):
    if not raw:
        return {}
    res = {"raw": raw}
    m = re.search(r"RAM\s+(\d+)/(\d+)MB", raw)
    if m:
        res["ram_used_mb"] = int(m.group(1))
        res["ram_total_mb"] = int(m.group(2))
    m = re.search(r"SWAP\s+(\d+)/(\d+)MB", raw)
    if m:
        res["swap_used_mb"] = int(m.group(1))
        res["swap_total_mb"] = int(m.group(2))
    m = re.search(r"GR3D_FREQ\s+(\d+)%", raw)
    if m:
        res["gr3d_pct"] = int(m.group(1))
    m = re.search(r"cpu@([\d.]+)C", raw)
    if m:
        res["cpu_temp_c"] = float(m.group(1))
    m = re.search(r"gpu@([\d.]+)C", raw)
    if m:
        res["gpu_temp_c"] = float(m.group(1))
    m = re.search(r"VDD_IN\s+(\d+)mW/(\d+)mW", raw)
    if m:
        res["vdd_in_mw"] = int(m.group(1))
    return res

def read_status():
    errors = []
    try:
        with urllib.request.urlopen(f"http://127.0.0.1:{port}/api/v1/status", timeout=1.0) as resp:
            if resp.status == 200:
                body = json.loads(resp.read().decode("utf-8"))
                return body.get("data", body), None
            errors.append(f"http_status:{resp.status}")
    except (urllib.error.URLError, TimeoutError, OSError, ValueError, json.JSONDecodeError) as exc:
        errors.append(f"http:{type(exc).__name__}:{exc}")
    try:
        proc = subprocess.run(
            [ctl_bin, "--config", cfg_path, "status", "--json"],
            capture_output=True, text=True, timeout=1.5,
        )
        if proc.returncode == 0 and proc.stdout.strip():
            return json.loads(proc.stdout), None
        errors.append(f"ctl_rc:{proc.returncode}:{proc.stderr.strip()[:120]}")
    except (subprocess.TimeoutExpired, OSError, ValueError, json.JSONDecodeError) as exc:
        errors.append(f"ctl:{type(exc).__name__}:{exc}")
    return None, "; ".join(errors) if errors else "status_unavailable"

while not stop_flag:
    t0 = time.monotonic()
    status_val, status_err = read_status()
    rec = {
        "ts_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "ts_unix": round(time.time(), 3),
        "meminfo": read_meminfo(),
        "processes": read_proc_rss(),
        "tegrastats": parse_tegra(latest_tegra["raw"]),
        "status": status_val,
    }
    if status_err is not None:
        rec["status_error"] = status_err
    if tegra_error is not None:
        rec["tegrastats_error"] = tegra_error
    sys.stdout.write(json.dumps(rec, ensure_ascii=False) + "\n")
    sys.stdout.flush()
    dt = time.monotonic() - t0
    if dt < 1.0:
        time.sleep(1.0 - dt)

if tegra_proc is not None:
    try:
        tegra_proc.terminate()
        tegra_proc.wait(timeout=2)
    except (subprocess.TimeoutExpired, OSError):
        tegra_proc.kill()
        try:
            tegra_proc.wait(timeout=2)
        except (subprocess.TimeoutExpired, OSError):
            pass
"""


def utc_now_iso() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def utc_compact_ts() -> str:
    return datetime.now(timezone.utc).strftime("%Y%m%d-%H%M%S")


def ssh_run(target: str, script: str, timeout: float = 60.0, check: bool = True) -> subprocess.CompletedProcess[str]:
    cmd = ["ssh", *SSH_BASE_OPTS, target, "bash", "-s"]
    proc = subprocess.run(cmd, input=script, text=True, capture_output=True, timeout=timeout)
    if check and proc.returncode != 0:
        raise RuntimeError(
            f"SSH command failed (rc={proc.returncode}) on {target}:\n"
            f"STDOUT: {proc.stdout[-800:]}\nSTDERR: {proc.stderr[-800:]}"
        )
    return proc


def scp_from_remote(target: str, remote_path: str, local_path: Path) -> bool:
    local_path.parent.mkdir(parents=True, exist_ok=True)
    proc = subprocess.run(
        ["scp", *SSH_BASE_OPTS, f"{target}:{remote_path}", str(local_path)],
        capture_output=True,
        text=True,
        timeout=60.0,
    )
    return proc.returncode == 0


def scp_to_remote(target: str, local_path: Path, remote_path: str) -> None:
    proc = subprocess.run(
        ["scp", *SSH_BASE_OPTS, str(local_path), f"{target}:{remote_path}"],
        capture_output=True,
        text=True,
        timeout=60.0,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"scp to {target}:{remote_path} failed: {proc.stderr}")


def percentile(values: list[float], q: float) -> float:
    ordered = sorted(values)
    n = len(ordered)
    if n == 0:
        return 0.0
    if n == 1:
        return float(ordered[0])
    pos = (n - 1) * (q / 100.0)
    lo = math.floor(pos)
    hi = math.ceil(pos)
    if lo == hi:
        return float(ordered[lo])
    return float(ordered[lo] + (ordered[hi] - ordered[lo]) * (pos - lo))


def median(values: list[float]) -> float:
    return percentile(values, 50.0)


def norm_zh(text: str) -> str:
    s = unicodedata.normalize("NFKC", text)
    chars: list[str] = []
    for ch in s:
        cat = unicodedata.category(ch)
        if cat[0] in ("P", "S") or ch.isspace():
            continue
        chars.append(ch.lower())
    return "".join(chars)


def norm_en(text: str) -> list[str]:
    s = unicodedata.normalize("NFKC", text).lower()
    # Keep internal apostrophes, turn everything else non-alnum into spaces.
    cleaned = re.sub(r"[^a-z0-9']+", " ", s)
    tokens = [tok.strip("'") for tok in cleaned.split()]
    return [t for t in tokens if t]


def _is_cjk(ch: str) -> bool:
    cp = ord(ch)
    return (
        0x4E00 <= cp <= 0x9FFF
        or 0x3400 <= cp <= 0x4DBF
        or 0xF900 <= cp <= 0xFAFF
        or 0x20000 <= cp <= 0x2A6DF
    )


def norm_mixed(text: str) -> list[str]:
    s = unicodedata.normalize("NFKC", text)
    tokens: list[str] = []
    ascii_buf: list[str] = []

    def flush_ascii() -> None:
        if ascii_buf:
            word = "".join(ascii_buf).strip("'").lower()
            if word:
                tokens.append(word)
            ascii_buf.clear()

    for ch in s:
        if _is_cjk(ch):
            flush_ascii()
            tokens.append(ch)
        elif ch.isalnum() or ch == "'":
            ascii_buf.append(ch)
        else:
            flush_ascii()
    flush_ascii()
    return tokens


def tokenize_for_lang(text: str, language: str) -> list[str]:
    if language == "zh":
        return list(norm_zh(text))
    if language == "en":
        return norm_en(text)
    return norm_mixed(text)


def levenshtein(a: list[str], b: list[str]) -> int:
    if a == b:
        return 0
    if not a:
        return len(b)
    if not b:
        return len(a)
    if len(a) < len(b):
        a, b = b, a
    prev = list(range(len(b) + 1))
    for i, ca in enumerate(a, 1):
        curr = [i]
        for j, cb in enumerate(b, 1):
            cost = 0 if ca == cb else 1
            curr.append(min(curr[j - 1] + 1, prev[j] + 1, prev[j - 1] + cost))
        prev = curr
    return prev[-1]


def compute_error_rate(ref_text: str, hyp_text: str, language: str) -> dict[str, Any]:
    ref_toks = tokenize_for_lang(ref_text, language)
    hyp_toks = tokenize_for_lang(hyp_text, language)
    dist = levenshtein(ref_toks, hyp_toks)
    rate = dist / max(1, len(ref_toks))
    metric_name = {"zh": "cer", "en": "wer"}.get(language, "ter")
    return {
        "metric": metric_name,
        "rate": round(rate, 4),
        "edit_distance": dist,
        "ref_len": len(ref_toks),
        "hyp_len": len(hyp_toks),
    }


def parse_latest_subtitle_records(text: str) -> tuple[list[dict[str, Any]], int]:
    """Parse JSONL subtitle lines into ordered finalized utterances and malformed line count."""
    utts: dict[str, dict[str, Any]] = {}
    order: list[str] = []
    malformed = 0
    for raw in text.splitlines():
        raw = raw.strip()
        if not raw:
            continue
        try:
            row = json.loads(raw)
        except json.JSONDecodeError:
            malformed += 1
            continue
        if not isinstance(row, dict):
            malformed += 1
            continue
        uid = row.get("utterance_id")
        if not isinstance(uid, str) or not uid:
            continue
        if uid not in utts:
            utts[uid] = {
                "uid": uid,
                "seq": row.get("seq", 0),
                "first_final": None,
                "latest": row,
                "latest_rev": row.get("revision", -1),
            }
            order.append(uid)
        entry = utts[uid]
        rev = row.get("revision")
        cur_rev = entry["latest_rev"]
        if rev is None or not isinstance(cur_rev, (int, float)) or (isinstance(rev, (int, float)) and rev >= cur_rev):
            entry["latest"] = row
            if rev is not None:
                entry["latest_rev"] = rev
        if row.get("final") is True and entry["first_final"] is None:
            entry["first_final"] = row
    return [utts[uid] for uid in order if utts[uid]["first_final"] is not None], malformed


def parse_subtitles_slice(path: Path) -> list[dict[str, Any]]:
    if not path.is_file():
        return []
    records, _ = parse_latest_subtitle_records(path.read_text(encoding="utf-8", errors="replace"))
    return records


def normalize_case_condition(case: dict[str, Any]) -> tuple[str, str]:
    condition = str(
        case.get("condition")
        or ("interfered" if (case.get("interference") or case.get("perturbations")) else "clean")
    )
    interference_type = str(
        case.get("interference_type") or ("none" if condition == "clean" else "unknown")
    )
    return condition, interference_type


def resolve_manifest_cases(manifest: dict[str, Any]) -> list[dict[str, Any]]:
    raw_cases = manifest.get("cases") or []
    cases_by_id = {c["id"]: c for c in raw_cases if isinstance(c, dict) and "id" in c}
    resolved: list[dict[str, Any]] = []
    for case in raw_cases:
        eff = dict(case)
        base_id = eff.get("base_case_id")
        if base_id and base_id in cases_by_id:
            base_case = cases_by_id[base_id]
            for key in INHERIT_CASE_KEYS:
                if key not in eff and key in base_case:
                    eff[key] = base_case[key]
        resolved.append(eff)
    return resolved


def extract_live_bridge_target_language(toml_text: str) -> str:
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


def patch_stress_toml(
    toml_text: str,
    run_dir: str,
    sub_path: str,
    cap_sub: int,
    pb_sub: int,
) -> str:
    """Section-aware TOML patcher for --vram-stress without leaking keys into [[models]]."""
    targets: dict[str, dict[str, str]] = {
        "daemon": {"run_dir": json.dumps(run_dir)},
        "pre": {
            "capture_device": json.dumps(f"plughw:CARD=Loopback,DEV=1,SUBDEV={cap_sub}"),
            "playback_device": json.dumps(f"plughw:CARD=Loopback,DEV=0,SUBDEV={pb_sub}"),
        },
        "bridge": {"subtitles_path": json.dumps(sub_path)},
    }
    seen_sections: set[str] = set()
    inserted_in_section: dict[str, set[str]] = {sec: set() for sec in targets}
    out_lines: list[str] = []
    current_section = ""

    def flush_missing(sec: str) -> None:
        if sec not in targets:
            return
        missing = [
            f"{k} = {v}"
            for k, v in targets[sec].items()
            if k not in inserted_in_section[sec]
        ]
        if not missing:
            return
        # Insert missing keys before trailing blank lines of the section.
        trail_blanks: list[str] = []
        while out_lines and out_lines[-1].strip() == "":
            trail_blanks.append(out_lines.pop())
        for kv in missing:
            out_lines.append(kv)
        while trail_blanks:
            out_lines.append(trail_blanks.pop())
        inserted_in_section[sec].update(targets[sec].keys())

    for line in toml_text.splitlines():
        m_sec = re.match(r"^\s*(\[\[[^\]]+\]\]|\[[^\]]+\])\s*(?:#.*)?$", line)
        if m_sec:
            flush_missing(current_section)
            hdr = m_sec.group(1)
            current_section = hdr if hdr.startswith("[[") else hdr[1:-1].strip()
            seen_sections.add(current_section)
            out_lines.append(line)
            continue
        if current_section in targets:
            m_kv = re.match(r"^\s*([A-Za-z0-9_-]+)\s*=", line)
            if m_kv and m_kv.group(1) in targets[current_section]:
                key = m_kv.group(1)
                if key not in inserted_in_section[current_section]:
                    out_lines.append(f"{key} = {targets[current_section][key]}")
                    inserted_in_section[current_section].add(key)
                continue
        out_lines.append(line)

    flush_missing(current_section)
    for sec, kv_map in targets.items():
        if sec not in seen_sections:
            if out_lines and out_lines[-1].strip() != "":
                out_lines.append("")
            out_lines.append(f"[{sec}]")
            for k, v in kv_map.items():
                out_lines.append(f"{k} = {v}")
    return "\n".join(out_lines) + "\n"


def _extract_step_mem_metrics(
    status: Any,
    telemetry_samples: list[dict[str, Any]] | None = None,
) -> tuple[float | None, float | None]:
    if not isinstance(status, dict):
        return None, None
    mem_avail = status.get("mem_available_mib")
    swap_mib = status.get("swap_mib")
    if mem_avail is None:
        hw_mem = ((status.get("hw") or {}).get("memory") or {}) if isinstance(status.get("hw"), dict) else {}
        tot_b = hw_mem.get("total_bytes")
        used_b = hw_mem.get("used_bytes")
        if isinstance(tot_b, (int, float)) and isinstance(used_b, (int, float)) and tot_b > 0:
            mem_avail = round(max(0.0, (tot_b - used_b) / (1024.0 * 1024.0)), 1)
    if (mem_avail is None or swap_mib is None) and telemetry_samples:
        step_ts = status.get("ts_unix")
        if not isinstance(step_ts, (int, float)):
            asr_ms = (status.get("asr") or {}).get("last_packet_unix_ms") if isinstance(status.get("asr"), dict) else None
            route_ms = (status.get("route") or {}).get("since_unix_ms") if isinstance(status.get("route"), dict) else None
            cand_ms = max(
                v for v in (asr_ms, route_ms) if isinstance(v, (int, float)) and v > 0
            ) if any(isinstance(v, (int, float)) and v > 0 for v in (asr_ms, route_ms)) else None
            if cand_ms is not None:
                step_ts = cand_ms / 1000.0
        if isinstance(step_ts, (int, float)):
            best = min(
                (s for s in telemetry_samples if isinstance(s.get("ts_unix"), (int, float))),
                key=lambda s: abs(float(s["ts_unix"]) - float(step_ts)),
                default=None,
            )
            if best is not None and abs(float(best["ts_unix"]) - float(step_ts)) <= 6.0:
                mi = best.get("meminfo") or {}
                if mem_avail is None and mi.get("MemAvailable_kB") is not None:
                    mem_avail = round(float(mi["MemAvailable_kB"]) / 1024.0, 1)
                if swap_mib is None and mi.get("SwapTotal_kB") is not None and mi.get("SwapFree_kB") is not None:
                    swap_mib = round(max(0.0, (float(mi["SwapTotal_kB"]) - float(mi["SwapFree_kB"])) / 1024.0), 1)
    return (
        round(float(mem_avail), 1) if isinstance(mem_avail, (int, float)) else None,
        round(float(swap_mib), 1) if isinstance(swap_mib, (int, float)) else None,
    )


def verify_vram_stress_steps(
    step_records: list[tuple[int, str, dict[str, Any]]],
    telemetry_samples: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    steps: list[dict[str, Any]] = []
    all_passed = True
    for step_idx, expected_mode, status in step_records:
        is_dict = isinstance(status, dict)
        om = status.get("output_mode") if is_dict else None
        applied = om.get("applied") if isinstance(om, dict) else None
        phase = om.get("phase") if isinstance(om, dict) else None
        last_error = om.get("last_error") if isinstance(om, dict) else "missing_output_mode"
        services_active = is_dict and (status.get("services_active") is True)
        rvc = status.get("rvc") if is_dict else None
        rvc_state = rvc.get("state") if isinstance(rvc, dict) else None
        rvc_model_id = rvc.get("model_id") if isinstance(rvc, dict) else None
        tts = status.get("tts") if is_dict else None
        tts_model_loaded = tts.get("model_loaded") if isinstance(tts, dict) else None
        if expected_mode == "rvc":
            rvc_ok = (rvc_state == "streaming") and (rvc_model_id is not None)
        else:
            rvc_ok = (rvc_state == "idle") and (rvc_model_id is None)
        if expected_mode == "broadcast":
            tts_ok = tts_model_loaded is True
        else:
            tts_ok = tts_model_loaded is False
        mem_available_mib, swap_mib = _extract_step_mem_metrics(status, telemetry_samples)
        procs = status.get("processes") if is_dict else None
        restarts_total = (
            sum(
                int((pinfo.get("restarts") or 0) if isinstance(pinfo, dict) else 0)
                for pinfo in procs.values()
            )
            if isinstance(procs, dict)
            else 0
        )
        ok = (
            (applied == expected_mode)
            and (phase == "applied")
            and (last_error is None)
            and services_active
            and (restarts_total == 0)
            and rvc_ok
            and tts_ok
        )
        if not ok:
            all_passed = False
        steps.append(
            {
                "step": step_idx,
                "expected_mode": expected_mode,
                "applied": applied,
                "phase": phase,
                "services_active": services_active,
                "restarts_total": restarts_total,
                "rvc_state": rvc_state,
                "rvc_model_id": rvc_model_id,
                "tts_model_loaded": tts_model_loaded,
                "mem_available_mib": mem_available_mib,
                "swap_mib": swap_mib,
                "last_error": last_error,
                "passed": ok,
            }
        )
    complete_sequence = (
        len(steps) == len(VRAM_STRESS_MODES)
        and [s["expected_mode"] for s in steps] == list(VRAM_STRESS_MODES)
        and [s["step"] for s in steps] == list(range(1, len(VRAM_STRESS_MODES) + 1))
    )
    if not complete_sequence:
        all_passed = False
    return {
        "enabled": True,
        "passed": all_passed,
        "step_count": len(steps),
        "steps": steps,
    }


def _classify_mt_echo_mismatch(
    zh_text: str,
    en_text: str,
    source_lang: str,
    target_lang: str,
    translate_ms: Any,
    t_status: Any,
) -> tuple[bool, bool]:
    """Return (is_echo, is_target_mismatch) for a finalized utterance."""
    if t_status != "completed" or not en_text:
        return False, False
    zh_norm = unicodedata.normalize("NFKC", zh_text).strip().casefold()
    en_norm = unicodedata.normalize("NFKC", en_text).strip().casefold()
    has_cjk = any(_is_cjk(ch) for ch in en_text)
    has_ascii_alpha = any("a" <= ch.lower() <= "z" for ch in en_text)
    if target_lang != source_lang:
        same_text = bool(zh_norm and en_norm and zh_norm == en_norm)
        script_mismatch = (
            (target_lang == "zh" and not has_cjk and has_ascii_alpha)
            or (target_lang == "en" and has_cjk and not has_ascii_alpha)
        )
        is_echo = same_text or (translate_ms == 0 and script_mismatch)
        is_mismatch = is_echo or script_mismatch
        return is_echo, is_mismatch
    return False, False


def is_unfinished_tail(text: str, language: str) -> bool:
    s = unicodedata.normalize("NFKC", text).strip()
    s_nopunc = re.sub(r"[。，！？,.!?;；：:\"'“”‘’]+$", "", s).strip()
    if not s_nopunc:
        return False
    if language in ("zh", "mixed"):
        has_sentence_end = bool(re.search(r"[。！？!?][\"'”’]*$", s))
        for w in UNFINISHED_TAILS_ZH:
            if s_nopunc.endswith(w):
                if w == "的" and has_sentence_end:
                    continue
                return True
    if language in ("en", "mixed"):
        low = s_nopunc.lower()
        for w in UNFINISHED_TAILS_EN:
            if low == w or low.endswith(" " + w):
                return True
    return False


def ordered_subseq_overlap(expected_toks: list[str], hyp_toks: list[str]) -> float:
    if not expected_toks or not hyp_toks:
        return 0.0
    i = 0
    matched = 0
    for tok in hyp_toks:
        if i < len(expected_toks) and tok == expected_toks[i]:
            matched += 1
            i += 1
    # Fallback bag overlap if ASR had minor substitution inside the window
    if matched / len(expected_toks) >= 0.5:
        return matched / len(expected_toks)
    exp_set: dict[str, int] = {}
    for t in expected_toks:
        exp_set[t] = exp_set.get(t, 0) + 1
    bag_hits = 0
    for t in hyp_toks:
        if exp_set.get(t, 0) > 0:
            bag_hits += 1
            exp_set[t] -= 1
    return bag_hits / len(expected_toks)


def evaluate_case_metrics(
    case: dict[str, Any],
    subtitles_path: Path,
    st_start: dict[str, Any] | None,
    st_final: dict[str, Any] | None,
    turn_trace_path: Path | None = None,
    verify_json_path: Path | None = None,
    isolated_counters: bool = False,
) -> dict[str, Any]:
    lang = case["language"]
    target_lang = case["target_language"]
    finals = parse_subtitles_slice(subtitles_path)
    hyp_parts: list[str] = []
    online_parts: list[str] = []
    en_parts: list[str] = []
    durs_s: list[float] = []
    short_frags = 0
    unfinished_cuts = 0
    premature_text_hits = 0
    over_10s = 0
    refinement_timeouts = 0
    completed_mt = 0
    failed_mt = 0
    skipped_mt = 0
    pending_mt = 0
    echoed_mt = 0
    target_mismatch_count = 0
    translate_ms_list: list[float] = []
    final_to_mt_ms_list: list[float] = []

    no_split_chunk_tails: list[list[str]] = []
    for ch in case.get("chunks", []):
        if not ch.get("should_split", True):
            toks = tokenize_for_lang(ch["text"], lang)
            if toks:
                no_split_chunk_tails.append(toks[-min(4, len(toks)):])

    utt_details: list[dict[str, Any]] = []
    for u in finals:
        ff = u["first_final"]
        lt = u["latest"]
        zh_text = str(lt.get("zh", "")).strip()
        en_text = str(lt.get("en", "")).strip()
        online_text = str(ff.get("online_text") or ff.get("zh") or "").strip()
        hyp_parts.append(zh_text)
        online_parts.append(online_text)
        if en_text:
            en_parts.append(en_text)

        sp = ff.get("audio_start_pts_ns") or lt.get("audio_start_pts_ns")
        ep = ff.get("audio_end_pts_ns") or lt.get("audio_end_pts_ns")
        dur_s = (ep - sp) / 1e9 if (sp is not None and ep is not None and ep >= sp) else None
        if dur_s is not None:
            durs_s.append(dur_s)
            if dur_s > 10.0:
                over_10s += 1
        vis_chars = len(tokenize_for_lang(zh_text, lang))
        if (dur_s is not None and dur_s < 1.0) or vis_chars <= 4:
            short_frags += 1

        unfin = is_unfinished_tail(zh_text, lang)
        if unfin:
            unfinished_cuts += 1

        seg_toks = tokenize_for_lang(zh_text, lang)
        tail_matched = any(
            len(seg_toks) >= len(tail) and seg_toks[-len(tail):] == tail
            for tail in no_split_chunk_tails
        )
        if unfin or tail_matched:
            premature_text_hits += 1

        if lt.get("refinement_error") == "refinement timeout":
            refinement_timeouts += 1
        t_status = lt.get("translation_status")
        if t_status == "completed":
            completed_mt += 1
        elif t_status == "failed":
            failed_mt += 1
        elif t_status == "skipped":
            skipped_mt += 1
        elif t_status == "pending":
            pending_mt += 1

        is_echo, is_mismatch = _classify_mt_echo_mismatch(
            zh_text, en_text, lang, target_lang, lt.get("translate_ms"), t_status
        )
        if is_echo:
            echoed_mt += 1
        if is_mismatch:
            target_mismatch_count += 1

        if lt.get("translate_ms") is not None:
            translate_ms_list.append(float(lt["translate_ms"]))
        rec_at = ff.get("received_at") or lt.get("received_at")
        if t_status == "completed" and lt.get("translated_at") is not None and rec_at is not None:
            final_to_mt_ms_list.append((float(lt["translated_at"]) - float(rec_at)) * 1000.0)

        utt_details.append(
            {
                "utterance_id": u["uid"],
                "seq": u["seq"],
                "dur_s": round(dur_s, 3) if dur_s is not None else None,
                "online_text": online_text,
                "zh": zh_text,
                "en": en_text,
                "refinement_status": lt.get("refinement_status"),
                "translation_status": t_status,
                "translate_ms": lt.get("translate_ms"),
                "mt_echo": is_echo,
                "mt_target_mismatch": is_mismatch,
            }
        )

    hyp_joined = " ".join(p for p in hyp_parts if p) if lang in ("en", "mixed") else "".join(hyp_parts)
    online_joined = " ".join(p for p in online_parts if p) if lang in ("en", "mixed") else "".join(online_parts)
    err_refined = compute_error_rate(case["reference_text"], hyp_joined, lang)
    err_online = compute_error_rate(case["reference_text"], online_joined, lang)

    expected_segs = case.get("expected_segments", [])
    expected_count = int(case.get("expected_segment_count", max(1, len(expected_segs))))
    n_finals = len(finals)

    missed_boundaries = 0
    if len(expected_segs) > 1 and n_finals > 0:
        hyp_seg_toks = [tokenize_for_lang(u["zh"], lang) for u in utt_details]
        exp_seg_toks = [tokenize_for_lang(s["text"], lang) for s in expected_segs]
        for b_idx in range(len(exp_seg_toks) - 1):
            merged = any(
                ordered_subseq_overlap(exp_seg_toks[b_idx], htoks) >= 0.5
                and ordered_subseq_overlap(exp_seg_toks[b_idx + 1], htoks) >= 0.5
                for htoks in hyp_seg_toks
            )
            if merged:
                missed_boundaries += 1

    over_merge_rate = (
        round(missed_boundaries / max(1, len(expected_segs) - 1), 4)
        if len(expected_segs) > 1
        else 0.0
    )
    premature_split_rate = round(premature_text_hits / n_finals, 4) if n_finals > 0 else 0.0

    def delta(section: str, key: str) -> int | None:
        if not st_final:
            return None
        v_end = (st_final.get(section) or {}).get(key)
        if v_end is None or isinstance(v_end, dict):
            return None
        if isolated_counters or not st_start:
            return int(v_end)
        v_start = (st_start.get(section) or {}).get(key)
        if v_start is None or isinstance(v_start, dict):
            return int(v_end)
        return max(0, int(v_end) - int(v_start))

    def dict_delta(section: str, key: str) -> dict[str, int] | None:
        if not st_final:
            return None
        v_end = (st_final.get(section) or {}).get(key)
        if not isinstance(v_end, dict):
            return None
        v_start = (st_start.get(section) or {}).get(key) if (st_start and not isolated_counters) else {}
        if not isinstance(v_start, dict):
            v_start = {}
        out: dict[str, int] = {}
        for k, val in v_end.items():
            if isinstance(val, (int, float)):
                sv = v_start.get(k, 0)
                out[k] = max(0, int(val) - (int(sv) if isinstance(sv, (int, float)) else 0))
        return out

    def aec_delta(key: str) -> int | None:
        if not st_final:
            return None
        v_end = ((st_final.get("pre") or {}).get("aec") or {}).get(key)
        if v_end is None or isinstance(v_end, dict):
            return None
        if isolated_counters or not st_start:
            return int(v_end)
        v_start = ((st_start.get("pre") or {}).get("aec") or {}).get(key)
        if v_start is None or isinstance(v_start, dict):
            return int(v_end)
        return max(0, int(v_end) - int(v_start))

    asr_finals_delta = delta("asr", "finals")
    asr_ring_dropped_delta = delta("asr", "ring_dropped")
    review_skipped_delta = delta("asr", "review_skipped")
    review_failed_delta = delta("asr", "review_failed")
    bridge_translated_delta = delta("bridge", "translated")
    bridge_translate_failed_delta = delta("bridge", "translate_failed")
    qc_rejected_delta = delta("bridge", "qc_rejected")
    tts_synth_delta = delta("tts", "synthesized")
    tts_skipped_delta = delta("tts", "skipped")
    tts_failed_delta = delta("tts", "failed")
    pre_tts_frames_delta = delta("pre", "tts_frames_played")
    pre_underruns_delta = delta("pre", "playback_underruns")
    pre_consumer_drops_delta = dict_delta("pre", "consumer_drops")

    aec_final = ((st_final or {}).get("pre") or {}).get("aec") or {}
    erle_db = aec_final.get("erle_db")

    observed_finals = asr_finals_delta if asr_finals_delta is not None else n_finals
    if observed_finals <= 0:
        qc_pass_rate = None
    elif completed_mt + failed_mt == 0 and skipped_mt > 0 and (bridge_translated_delta or 0) == 0:
        qc_pass_rate = None
    elif qc_rejected_delta is not None or bridge_translate_failed_delta is not None:
        mt_failures = max(qc_rejected_delta or 0, bridge_translate_failed_delta or 0, failed_mt)
        qc_pass_rate = round(max(0.0, 1.0 - (mt_failures / observed_finals)), 4)
    elif completed_mt + failed_mt > 0:
        qc_pass_rate = round(completed_mt / (completed_mt + failed_mt), 4)
    else:
        qc_pass_rate = None

    silent_drop_rate = (
        round(max(0.0, 1.0 - (tts_synth_delta / observed_finals)), 4)
        if tts_synth_delta is not None and observed_finals > 0
        else None
    )

    turn_trace_summary = None
    if turn_trace_path and turn_trace_path.is_file():
        rows = []
        for ln in turn_trace_path.read_text(encoding="utf-8", errors="replace").splitlines():
            ln = ln.strip()
            if ln:
                try:
                    rows.append(json.loads(ln))
                except json.JSONDecodeError:
                    pass
        reasons: dict[str, int] = {}
        for r in rows:
            rs = str(r.get("reason", "unknown"))
            reasons[rs] = reasons.get(rs, 0) + 1
        turn_trace_summary = {"count": len(rows), "reasons": reasons}

    verify_summary = None
    if verify_json_path and verify_json_path.is_file():
        try:
            vd = json.loads(verify_json_path.read_text(encoding="utf-8"))
            verify_summary = {
                "mode": vd.get("mode"),
                "passed": vd.get("passed"),
                "strict_passed": vd.get("strict_passed"),
                "summary": vd.get("summary"),
                "playback": (vd.get("metrics") or {}).get("playback"),
            }
        except json.JSONDecodeError:
            pass

    condition, interference_type = normalize_case_condition(case)

    return {
        "case_id": case["id"],
        "category": case["category"],
        "subcategory": case.get("subcategory"),
        "condition": condition,
        "interference_type": interference_type,
        "language": lang,
        "target_language": target_lang,
        "short_response": bool(case.get("short_response", False)),
        "reference_text": case["reference_text"],
        "hypothesis_text": hyp_joined,
        "online_hypothesis_text": online_joined,
        "translation_text": " ".join(en_parts),
        "asr_accuracy": err_refined,
        "asr_online_accuracy": err_online,
        "segmentation": {
            "segment_count": n_finals,
            "expected_segment_count": expected_count,
            "expected_segment_range": case.get("expected_segment_range"),
            "count_delta": n_finals - expected_count,
            "count_ratio": round(n_finals / max(1, expected_count), 3),
            "premature_split_hits": premature_text_hits,
            "premature_split_rate": premature_split_rate,
            "missed_expected_boundaries": missed_boundaries,
            "over_merge_rate": over_merge_rate,
            "short_frag_count": short_frags,
            "short_frag_rate": round(short_frags / n_finals, 4) if n_finals else None,
            "unfinished_tail_count": unfinished_cuts,
            "unfinished_tail_rate": round(unfinished_cuts / n_finals, 4) if n_finals else None,
            "under_split_over_10s_count": over_10s,
            "under_split_over_10s_rate": round(over_10s / len(durs_s), 4) if durs_s else None,
            "utt_dur_min_s": round(min(durs_s), 2) if durs_s else None,
            "utt_dur_median_s": round(median(durs_s), 2) if durs_s else None,
            "utt_dur_p95_s": round(percentile(durs_s, 95.0), 2) if durs_s else None,
            "utt_dur_max_s": round(max(durs_s), 2) if durs_s else None,
        },
        "translation_qc": {
            "completed": completed_mt,
            "failed": failed_mt,
            "skipped": skipped_mt,
            "pending": pending_mt,
            "echoed_mt": echoed_mt,
            "target_mismatch_count": target_mismatch_count,
            "completed_rate": round(completed_mt / n_finals, 4) if n_finals else 0.0,
            "bridge_translated_delta": bridge_translated_delta,
            "bridge_translate_failed_delta": bridge_translate_failed_delta,
            "qc_rejected_delta": qc_rejected_delta,
            "qc_pass_rate": qc_pass_rate,
            "refinement_timeouts": refinement_timeouts,
            "translate_ms_p50": round(median(translate_ms_list), 1) if translate_ms_list else None,
            "translate_ms_p95": round(percentile(translate_ms_list, 95.0), 1) if translate_ms_list else None,
            "final_to_mt_p50_ms": round(median(final_to_mt_ms_list), 1) if final_to_mt_ms_list else None,
            "final_to_mt_p95_ms": round(percentile(final_to_mt_ms_list, 95.0), 1) if final_to_mt_ms_list else None,
        },
        "pipeline_health": {
            "asr_finals_delta": asr_finals_delta,
            "asr_ring_dropped_delta": asr_ring_dropped_delta,
            "review_skipped_delta": review_skipped_delta,
            "review_failed_delta": review_failed_delta,
            "tts_synthesized_delta": tts_synth_delta,
            "tts_skipped_delta": tts_skipped_delta,
            "tts_failed_delta": tts_failed_delta,
            "silent_drop_rate": silent_drop_rate,
            "pre_tts_frames_played_delta": pre_tts_frames_delta,
            "pre_playback_underruns_delta": pre_underruns_delta,
            "pre_consumer_drops_delta": pre_consumer_drops_delta,
            "aec_erle_db": erle_db,
            "aec_resets_delta": aec_delta("resets"),
            "aec_capture_clips_delta": aec_delta("capture_clips"),
            "aec_ref_underruns_delta": aec_delta("ref_underruns"),
        },
        "turn_trace": turn_trace_summary,
        "verify_language_run": verify_summary,
        "utterances": utt_details,
    }


def summarize_telemetry_samples(samples: list[dict[str, Any]]) -> dict[str, Any]:
    if not samples:
        return {"sample_count": 0}
    mem_total_mib = None
    mem_avail: list[float] = []
    mem_used: list[float] = []
    swap_used: list[float] = []
    gpu_loads: list[float] = []
    proc_rss_max: dict[str, float] = {}
    proc_hwm_max: dict[str, float] = {}

    for s in samples:
        mi = s.get("meminfo") or {}
        tot_kb = mi.get("MemTotal_kB")
        avail_kb = mi.get("MemAvailable_kB")
        if tot_kb:
            mem_total_mib = round(tot_kb / 1024.0, 1)
        if avail_kb is not None:
            avail_mib = avail_kb / 1024.0
            mem_avail.append(avail_mib)
            if tot_kb:
                mem_used.append((tot_kb - avail_kb) / 1024.0)
        st_kb = mi.get("SwapTotal_kB")
        sf_kb = mi.get("SwapFree_kB")
        if st_kb is not None and sf_kb is not None:
            swap_used.append((st_kb - sf_kb) / 1024.0)
        tg = s.get("tegrastats") or {}
        if tg.get("gr3d_pct") is not None:
            gpu_loads.append(float(tg["gr3d_pct"]))
        for pname, pinfo in (s.get("processes") or {}).items():
            rss = pinfo.get("vm_rss_kb")
            hwm = pinfo.get("vm_hwm_kb")
            if rss is not None:
                mib = round(rss / 1024.0, 1)
                proc_rss_max[pname] = max(proc_rss_max.get(pname, 0.0), mib)
            if hwm is not None:
                mib = round(hwm / 1024.0, 1)
                proc_hwm_max[pname] = max(proc_hwm_max.get(pname, 0.0), mib)

    return {
        "sample_count": len(samples),
        "mem_total_mib": mem_total_mib,
        "mem_available_min_mib": round(min(mem_avail), 1) if mem_avail else None,
        "mem_available_max_mib": round(max(mem_avail), 1) if mem_avail else None,
        "mem_used_start_mib": round(mem_used[0], 1) if mem_used else None,
        "mem_used_end_mib": round(mem_used[-1], 1) if mem_used else None,
        "mem_growth_mib": round(mem_used[-1] - mem_used[0], 1) if len(mem_used) >= 2 else 0.0,
        "swap_used_max_mib": round(max(swap_used), 1) if swap_used else None,
        "gpu_load_pct_p50": round(median(gpu_loads), 1) if gpu_loads else None,
        "gpu_load_pct_p95": round(percentile(gpu_loads, 95.0), 1) if gpu_loads else None,
        "gpu_load_pct_max": round(max(gpu_loads), 1) if gpu_loads else None,
        "process_rss_max_mib": dict(sorted(proc_rss_max.items())),
        "process_hwm_max_mib": dict(sorted(proc_hwm_max.items())),
        "mem_available_above_700_mib": (min(mem_avail) >= VRAM_SAFE_THRESHOLD_MIB) if mem_avail else None,
    }


class JetsonTelemetryCollector:
    """Streams 1 Hz memory/VRAM/status telemetry from Jetson over a single SSH session."""

    def __init__(self, target: str, http_port: int, runtime_dir: str, out_dir: Path) -> None:
        self.target = target
        self.http_port = http_port
        self.runtime_dir = runtime_dir
        self.mem_path = out_dir / "telemetry_mem.jsonl"
        self.status_path = out_dir / "status_timeline.jsonl"
        self._proc: subprocess.Popen[str] | None = None
        self._thread: threading.Thread | None = None
        self._stop_ev = threading.Event()
        self.samples: list[dict[str, Any]] = []
        self._lock = threading.Lock()

    def start(self) -> None:
        self._proc = subprocess.Popen(
            [
                "ssh",
                *SSH_BASE_OPTS,
                self.target,
                "python3",
                "-u",
                "-",
                str(self.http_port),
                self.runtime_dir,
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            bufsize=1,
        )
        assert self._proc.stdin is not None
        self._proc.stdin.write(REMOTE_TELEMETRY_PY)
        self._proc.stdin.close()
        self._thread = threading.Thread(target=self._reader_loop, daemon=True)
        self._thread.start()

    def _reader_loop(self) -> None:
        assert self._proc is not None and self._proc.stdout is not None
        with (
            self.mem_path.open("a", encoding="utf-8") as mem_fh,
            self.status_path.open("a", encoding="utf-8") as st_fh,
        ):
            for line in self._proc.stdout:
                if self._stop_ev.is_set():
                    break
                line = line.strip()
                if not line:
                    continue
                try:
                    rec = json.loads(line)
                except json.JSONDecodeError:
                    continue
                mem_rec = {
                    "ts_utc": rec.get("ts_utc"),
                    "ts_unix": rec.get("ts_unix"),
                    "meminfo": rec.get("meminfo"),
                    "processes": rec.get("processes"),
                    "tegrastats": rec.get("tegrastats"),
                }
                if rec.get("tegrastats_error") is not None:
                    mem_rec["tegrastats_error"] = rec.get("tegrastats_error")
                mem_fh.write(json.dumps(mem_rec, ensure_ascii=False) + "\n")
                mem_fh.flush()
                with self._lock:
                    self.samples.append(mem_rec)
                if rec.get("status") is not None or rec.get("status_error") is not None:
                    st_rec = {
                        "ts_utc": rec.get("ts_utc"),
                        "ts_unix": rec.get("ts_unix"),
                        "status": rec.get("status"),
                    }
                    if rec.get("status_error") is not None:
                        st_rec["status_error"] = rec.get("status_error")
                    st_fh.write(json.dumps(st_rec, ensure_ascii=False) + "\n")
                    st_fh.flush()

    def stop(self) -> None:
        self._stop_ev.set()
        if self._proc is not None and self._proc.poll() is None:
            self._proc.terminate()
            try:
                self._proc.wait(timeout=4)
            except subprocess.TimeoutExpired:
                self._proc.kill()
                self._proc.wait()
        if self._thread is not None:
            self._thread.join(timeout=3)

    def summarize(self) -> dict[str, Any]:
        with self._lock:
            samples = list(self.samples)
        return summarize_telemetry_samples(samples)


def jetson_get_status(target: str, runtime_dir: str, cfg_override: str | None = None) -> dict[str, Any]:
    cfg_expr = shlex.quote(cfg_override) if cfg_override else f"{runtime_dir}/mozart.toml"
    script = f"""
set -euo pipefail
{runtime_dir}/bin/mozart-ctl --config {cfg_expr} status --json
"""
    proc = ssh_run(target, script, timeout=20.0)
    return json.loads(proc.stdout)


def jetson_wait_drain_acoustic(
    target: str,
    runtime_dir: str,
    sub_offset_start: int,
    timeout_s: int,
) -> tuple[bool, dict[str, Any], str | None]:
    parse_fn_src = inspect.getsource(parse_latest_subtitle_records)
    script = f"""
python3 - <<'PY'
from __future__ import annotations
import json, os, subprocess, sys, time
from typing import Any

{parse_fn_src}

runtime_dir = os.path.expanduser({runtime_dir!r})
ctl_bin = os.path.join(runtime_dir, "bin", "mozart-ctl")
cfg_path = os.path.join(runtime_dir, "mozart.toml")
sub_path = os.path.expanduser({DEFAULT_REMOTE_SUBTITLES_PATH!r})
sub_offset = {int(sub_offset_start)}
timeout_s = {int(timeout_s)}

deadline = time.monotonic() + timeout_s
stable = 0
prev_sig = None
last_st = None
last_err = None

while time.monotonic() < deadline:
    try:
        proc = subprocess.run([ctl_bin, "--config", cfg_path, "status", "--json"], capture_output=True, text=True, timeout=4.0)
        if proc.returncode != 0 or not proc.stdout.strip():
            last_err = f"ctl_rc:{{proc.returncode}}:{{proc.stderr.strip()[:160]}}"
            stable = 0
            time.sleep(1.0)
            continue
        st = json.loads(proc.stdout)
        last_st = st
        last_err = None
    except (subprocess.TimeoutExpired, OSError, json.JSONDecodeError, ValueError) as exc:
        last_err = f"{{type(exc).__name__}}:{{exc}}"
        stable = 0
        time.sleep(1.0)
        continue

    asr = st.get("asr") or {{}}
    br = st.get("bridge") or {{}}
    tts = st.get("tts") or {{}}
    pre = st.get("pre") or {{}}

    tq = br.get("translate_queue_depth", 0)
    sq = br.get("speech_queue_depth", 0)
    tts_q = tts.get("queue_depth", 0)
    tts_idle = (tts.get("state") == "idle")

    sub_pending = 0
    sub_finals = 0
    if os.path.isfile(sub_path):
        with open(sub_path, "rb") as fh:
            fh.seek(sub_offset)
            chunk = fh.read().decode("utf-8", errors="replace")
        records, malformed = parse_latest_subtitle_records(chunk)
        sub_pending += malformed
        for u in records:
            sub_finals += 1
            row = u["latest"]
            if row.get("refinement_status") == "pending" or row.get("translation_status") == "pending":
                sub_pending += 1

    sig = (asr.get("finals"), br.get("translated"), br.get("qc_rejected"), tts.get("synthesized"), pre.get("tts_frames_played"), sub_finals)
    if tq == 0 and sq == 0 and tts_q == 0 and tts_idle and sub_pending == 0:
        if sig == prev_sig:
            stable += 1
        else:
            prev_sig = sig
            stable = 1
        if stable >= 3:
            print(json.dumps({{"drained": True, "status": st, "drain_error": None}}))
            sys.exit(0)
    else:
        prev_sig = None
        stable = 0
    time.sleep(1.0)

print(json.dumps({{"drained": False, "status": last_st, "drain_error": last_err or "drain_timeout"}}))
PY
"""
    proc = ssh_run(target, script, timeout=float(timeout_s) + 15.0)
    res = json.loads(proc.stdout.strip().splitlines()[-1])
    return bool(res.get("drained")), res.get("status") or {}, res.get("drain_error")


def run_acoustic_mode(
    args: argparse.Namespace,
    manifest: dict[str, Any],
    cases: list[dict[str, Any]],
    audio_dir: Path,
    out_dir: Path,
) -> tuple[list[dict[str, Any]], dict[str, Any]]:
    target = args.target
    runtime_dir = args.runtime_dir
    interference_log = out_dir / "interference_log.jsonl"
    logs_dir = out_dir / "logs"
    logs_dir.mkdir(parents=True, exist_ok=True)

    # Verify live mozart.service is active without restarting it.
    probe = ssh_run(
        target,
        f"""
set -euo pipefail
systemctl is-active mozart.service
cat {runtime_dir}/mozart.toml
""",
    )
    lines = probe.stdout.splitlines()
    if not lines or lines[0].strip() != "active":
        raise RuntimeError(f"mozart.service is not active on {target}: {probe.stdout}")
    (logs_dir / "mozart.toml").write_text("\n".join(lines[1:]) + "\n", encoding="utf-8")
    if not scp_from_remote(target, f"{runtime_dir}/deploy.json", logs_dir / "deploy.json"):
        print(f"Warning: optional {runtime_dir}/deploy.json not found on {target}", file=sys.stderr)

    st_baseline = jetson_get_status(target, runtime_dir)
    (logs_dir / "st-baseline.json").write_text(json.dumps(st_baseline, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    if not st_baseline.get("services_active"):
        raise RuntimeError("mozart.service reports services_active=false")

    orig_pb = str(((st_baseline.get("pre") or {}).get("playback_device")) or "plughw:CARD=Device,DEV=0")
    orig_mute = bool(st_baseline.get("mute", False))
    orig_route = (st_baseline.get("route") or {}).get("active")

    remote_work = f"/tmp/mozart-eval-acoustic-{utc_compact_ts()}-{os.getpid()}"
    changed_pb = False
    changed_mute = False
    remote_dir_created = False
    telemetry: JetsonTelemetryCollector | None = None
    case_results: list[dict[str, Any]] = []
    stop_requested = False

    def restore_acoustic_state() -> None:
        nonlocal changed_pb, changed_mute, remote_dir_created
        if telemetry is not None:
            telemetry.stop()
        if remote_dir_created:
            ssh_run(
                target,
                f"pkill -f {shlex.quote(remote_work)} >/dev/null 2>&1 || true; rm -rf {shlex.quote(remote_work)}",
                timeout=30.0,
                check=False,
            )
            remote_dir_created = False
        if changed_mute:
            mute_arg = "on" if orig_mute else "off"
            print(f"Restoring Jetson mute -> {mute_arg}...", flush=True)
            res_mute = ssh_run(
                target,
                f"{runtime_dir}/bin/mozart-ctl --config {runtime_dir}/mozart.toml mute {mute_arg}",
                timeout=20.0,
                check=False,
            )
            if res_mute.returncode != 0:
                print(f"Warning: failed to restore mute={mute_arg}: {res_mute.stderr.strip()}", file=sys.stderr)
            changed_mute = False
        if changed_pb:
            print(f"Restoring Jetson playback_device -> {orig_pb} via 2-step hot-swap...", flush=True)
            res_pb = ssh_run(
                target,
                f"""
set -euo pipefail
CTL={runtime_dir}/bin/mozart-ctl
CFG={runtime_dir}/mozart.toml
"$CTL" --config "$CFG" device use playback null
"$CTL" --config "$CFG" device use playback {shlex.quote(orig_pb)}
""",
                timeout=30.0,
                check=False,
            )
            if res_pb.returncode != 0:
                print(f"Warning: failed to restore playback_device={orig_pb}: {res_pb.stderr.strip()}", file=sys.stderr)
            changed_pb = False

    def handle_sig(signum: int, _frame: Any) -> None:
        nonlocal stop_requested
        stop_requested = True
        raise KeyboardInterrupt(f"received signal {signum}")

    old_sigterm = signal.signal(signal.SIGTERM, handle_sig)
    old_sigint = signal.signal(signal.SIGINT, handle_sig)

    try:
        # Validate all local WAVs exist and upload unique WAVs once to Jetson.
        wav_paths_to_upload: dict[str, Path] = {}
        for case in cases:
            wav_path = audio_dir / case["wav_filename"]
            if not wav_path.is_file():
                raise FileNotFoundError(f"Missing WAV file: {wav_path}")
            wav_paths_to_upload.setdefault(case["wav_filename"], wav_path)

        ssh_run(target, f"mkdir -p {shlex.quote(remote_work)}")
        remote_dir_created = True
        print(f"Uploading {len(wav_paths_to_upload)} WAV(s) to Jetson {remote_work}...", flush=True)
        for fn, local_wav in wav_paths_to_upload.items():
            scp_to_remote(target, local_wav, f"{remote_work}/{fn}")

        # Share card 0: Device between mozart-pre and Jetson aplay via 2-step dmix hot-swap.
        if orig_pb != DMIX_PLAYBACK_DEVICE:
            print(f"Hot-swapping Jetson playback_device ({orig_pb} -> null -> {DMIX_PLAYBACK_DEVICE})...", flush=True)
            changed_pb = True
            ssh_run(
                target,
                f"""
set -euo pipefail
CTL={runtime_dir}/bin/mozart-ctl
CFG={runtime_dir}/mozart.toml
"$CTL" --config "$CFG" device use playback null
"$CTL" --config "$CFG" device use playback {shlex.quote(DMIX_PLAYBACK_DEVICE)}
""",
                timeout=30.0,
            )

        # In direct mode, mute speaker passthrough so mic pickup does not feed back through dmix.
        if orig_route == "direct" and not orig_mute:
            print("Enabling Jetson mute on (route=direct) to prevent mic-to-speaker feedback...", flush=True)
            changed_mute = True
            ssh_run(
                target,
                f"{runtime_dir}/bin/mozart-ctl --config {runtime_dir}/mozart.toml mute on",
                timeout=20.0,
            )

        time.sleep(0.5)
        sub_init_proc = ssh_run(
            target,
            f"stat -c '%s' {DEFAULT_REMOTE_SUBTITLES_PATH} 2>/dev/null || echo 0",
        )
        prev_sub_end_offset = int(sub_init_proc.stdout.strip() or "0")

        telemetry = JetsonTelemetryCollector(target, args.http_port, runtime_dir, out_dir)
        telemetry.start()

        for rep in range(args.repeat):
            for idx, case in enumerate(cases, 1):
                if stop_requested:
                    break
                case_tag = case["id"] if args.repeat == 1 else f"{case['id']}__rep{rep}"
                case_dir = out_dir / "cases" / case_tag
                case_logs_dir = case_dir / "logs"
                case_logs_dir.mkdir(parents=True, exist_ok=True)
                remote_wav = f"{remote_work}/{case['wav_filename']}"

                # Pre-case snapshot + ambient check
                pre_info = ssh_run(
                    target,
                    f"""
python3 - <<'PY'
import json, os, subprocess
runtime_dir = os.path.expanduser({runtime_dir!r})
sub_path = os.path.expanduser({DEFAULT_REMOTE_SUBTITLES_PATH!r})
log_dir = os.path.join(runtime_dir, "run", "logs")
sub_size = os.path.getsize(sub_path) if os.path.isfile(sub_path) else 0
log_lines = {{}}
for name in ("asr.log", "bridge.log", "tts.log", "pre.log"):
    p = os.path.join(log_dir, name)
    if os.path.isfile(p):
        with open(p, "rb") as fh:
            log_lines[name] = sum(1 for _ in fh)
    else:
        log_lines[name] = 0
st = json.loads(subprocess.check_output([os.path.join(runtime_dir, "bin", "mozart-ctl"), "--config", os.path.join(runtime_dir, "mozart.toml"), "status", "--json"], text=True))
print(json.dumps({{"sub_offset": sub_size, "log_lines": log_lines, "status": st}}))
PY
""",
                )
                pre_snap = json.loads(pre_info.stdout.strip())
                sub_start = int(pre_snap["sub_offset"])
                st_start = pre_snap["status"]
                log_lines_start = pre_snap["log_lines"]
                (case_dir / "st-start.json").write_text(json.dumps(st_start, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

                if sub_start > prev_sub_end_offset:
                    amb_rec = {
                        "ts_utc": utc_now_iso(),
                        "event": "ambient_utterance_between_cases",
                        "case_id": case_tag,
                        "bytes_delta": sub_start - prev_sub_end_offset,
                        "tag": args.tag,
                    }
                    with interference_log.open("a", encoding="utf-8") as fh:
                        fh.write(json.dumps(amb_rec, ensure_ascii=False) + "\n")

                print(
                    f"[{idx}/{len(cases)}] (rep {rep+1}/{args.repeat}) playing {case_tag} on Jetson ({target}) via {DMIX_PLAYBACK_DEVICE}...",
                    flush=True,
                )
                t_play_start = utc_now_iso()
                t0_mono = time.monotonic()
                play_proc = ssh_run(
                    target,
                    f"aplay -q -D {shlex.quote(DMIX_PLAYBACK_DEVICE)} {shlex.quote(remote_wav)}",
                    timeout=max(120.0, float(case.get("total_duration_s", 30.0)) + 60.0),
                    check=False,
                )
                t_play_end = utc_now_iso()
                play_dur_s = round(time.monotonic() - t0_mono, 3)
                if play_proc.returncode != 0:
                    raise RuntimeError(
                        f"Jetson aplay failed for {remote_wav} (rc={play_proc.returncode}): "
                        f"{play_proc.stderr.strip()}"
                    )

                drained, st_final, drain_error = jetson_wait_drain_acoustic(
                    target, runtime_dir, sub_start, args.drain_timeout
                )
                if not st_final:
                    st_final = jetson_get_status(target, runtime_dir)
                (case_dir / "st-final.json").write_text(json.dumps(st_final, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

                # Extract subtitles delta + log slices
                post_info = ssh_run(
                    target,
                    f"""
python3 - <<'PY'
import json, os
runtime_dir = os.path.expanduser({runtime_dir!r})
sub_path = os.path.expanduser({DEFAULT_REMOTE_SUBTITLES_PATH!r})
log_dir = os.path.join(runtime_dir, "run", "logs")
sub_start = {sub_start}
log_lines_start = {json.dumps(log_lines_start)}
sub_text = ""
sub_end = sub_start
if os.path.isfile(sub_path):
    with open(sub_path, "rb") as fh:
        fh.seek(sub_start)
        raw = fh.read()
        sub_end = sub_start + len(raw)
        sub_text = raw.decode("utf-8", errors="replace")
logs_delta = {{}}
for name, start_ln in log_lines_start.items():
    p = os.path.join(log_dir, name)
    if os.path.isfile(p):
        with open(p, encoding="utf-8", errors="replace") as fh:
            lines = fh.readlines()
        logs_delta[name] = "".join(lines[start_ln:])
    else:
        logs_delta[name] = ""
print(json.dumps({{"sub_end": sub_end, "sub_text": sub_text, "logs_delta": logs_delta}}, ensure_ascii=False))
PY
""",
                )
                post_data = json.loads(post_info.stdout.strip())
                prev_sub_end_offset = int(post_data["sub_end"])
                sub_file = case_dir / "subtitles.jsonl"
                sub_file.write_text(post_data["sub_text"], encoding="utf-8")
                for lname, lcontent in (post_data.get("logs_delta") or {}).items():
                    (case_logs_dir / lname).write_text(lcontent, encoding="utf-8")

                case_metric = evaluate_case_metrics(
                    case,
                    sub_file,
                    st_start,
                    st_final,
                    isolated_counters=False,
                )
                case_metric["repeat_index"] = rep
                case_metric["tag"] = args.tag
                case_metric["t_play_start"] = t_play_start
                case_metric["t_play_end"] = t_play_end
                case_metric["play_wall_s"] = play_dur_s
                case_metric["drained"] = drained
                if drain_error is not None:
                    case_metric["drain_error"] = drain_error

                # Check acoustic capture / interference anomalies
                aec_resets_d = case_metric["pipeline_health"].get("aec_resets_delta") or 0
                aec_clips_d = case_metric["pipeline_health"].get("aec_capture_clips_delta") or 0
                if aec_resets_d > 0 or aec_clips_d > 0 or not drained:
                    with interference_log.open("a", encoding="utf-8") as fh:
                        fh.write(
                            json.dumps(
                                {
                                    "ts_utc": utc_now_iso(),
                                    "event": "acoustic_anomaly",
                                    "case_id": case_tag,
                                    "aec_resets_delta": aec_resets_d,
                                    "aec_capture_clips_delta": aec_clips_d,
                                    "drained": drained,
                                    "drain_error": drain_error,
                                    "tag": args.tag,
                                },
                                ensure_ascii=False,
                            )
                            + "\n"
                        )

                case_results.append(case_metric)
                acc = case_metric["asr_accuracy"]
                seg = case_metric["segmentation"]
                print(
                    f"    -> finals={seg['segment_count']} (exp={seg['expected_segment_count']}), "
                    f"{acc['metric'].upper()}={acc['rate']:.3f}, "
                    f"hyp={case_metric['hypothesis_text'][:60]!r}",
                    flush=True,
                )
                if args.inter_case_gap > 0 and idx < len(cases):
                    time.sleep(args.inter_case_gap)
    finally:
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        try:
            restore_acoustic_state()
        finally:
            signal.signal(signal.SIGTERM, old_sigterm)
            signal.signal(signal.SIGINT, old_sigint)

    if not interference_log.exists():
        interference_log.write_text("", encoding="utf-8")
    return case_results, telemetry.summarize() if telemetry is not None else {"sample_count": 0}


def build_vram_stress_remote_script(
    runtime_dir: str,
    assets_dir: str,
    remote_work: str,
    stress_toml_text: str,
) -> str:
    modes_str = " ".join(VRAM_STRESS_MODES)
    toml_body = stress_toml_text.rstrip("\n")
    return f"""
set -euo pipefail
RUNTIME_DIR={runtime_dir}
ASSETS_DIR={assets_dir}
BIN_DIR="$RUNTIME_DIR/bin"
RSTRESS={shlex.quote(remote_work)}/vram_stress
mkdir -p "$RSTRESS/run" "$RSTRESS/state"

cat > "$RSTRESS/stress.toml" <<'MOZART_STRESS_TOML'
{toml_body}
MOZART_STRESS_TOML

export PATH="$BIN_DIR:$PATH"
export LD_LIBRARY_PATH="$ASSETS_DIR/lib:$ASSETS_DIR/llama${{LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}}"
export ORT_DYLIB_PATH="$ASSETS_DIR/lib/ort/libonnxruntime.so"
export MOZART_LLAMA_BIN="$ASSETS_DIR/llama/llama-server"
export MOZART_STATE_DIR="$RSTRESS/state"

cleanup_stress() {{
  "$BIN_DIR/mozart-ctl" --config "$RSTRESS/stress.toml" down >/dev/null 2>&1 || true
}}
trap cleanup_stress EXIT

"$BIN_DIR/mozart-ctl" --config "$RSTRESS/stress.toml" up

STRESS_READY=0
for _ in $(seq 1 60); do
  if "$BIN_DIR/mozart-ctl" --config "$RSTRESS/stress.toml" status --json > "$RSTRESS/st_up.json"; then
    OK=$(python3 - "$RSTRESS/st_up.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1], encoding="utf-8"))
om = d.get("output_mode") or {{}}
print("1" if d.get("services_active") is True and om.get("phase") == "applied" else "0")
PY
)
    if [ "$OK" = "1" ]; then
      STRESS_READY=1
      break
    fi
  fi
  sleep 1
done
if [ "$STRESS_READY" != "1" ]; then
  echo "vram-stress stack failed to become ready" >&2
  [ -f "$RSTRESS/st_up.json" ] && cat "$RSTRESS/st_up.json" >&2 || true
  exit 1
fi

step_idx=0
for mode in {modes_str}; do
  step_idx=$((step_idx + 1))
  "$BIN_DIR/mozart-ctl" --config "$RSTRESS/stress.toml" mode "$mode"
  STEP_SNAP="$RSTRESS/st_step_${{step_idx}}_${{mode}}.json"
  MODE_APPLIED=0
  for _ in $(seq 1 30); do
    "$BIN_DIR/mozart-ctl" --config "$RSTRESS/stress.toml" status --json > "$STEP_SNAP"
    OK=$(python3 - "$STEP_SNAP" "$mode" <<'PY'
import json, sys
d = json.load(open(sys.argv[1], encoding="utf-8"))
om = d.get("output_mode") or {{}}
print("1" if om.get("applied") == sys.argv[2] and om.get("phase") == "applied" else "0")
PY
)
    if [ "$OK" = "1" ]; then
      MODE_APPLIED=1
      break
    fi
    sleep 1
  done
  if [ "$MODE_APPLIED" != "1" ]; then
    echo "vram-stress step ${{step_idx}} failed to apply mode=$mode" >&2
    cat "$STEP_SNAP" >&2
    exit 1
  fi
  sleep 4
  "$BIN_DIR/mozart-ctl" --config "$RSTRESS/stress.toml" status --json > "$STEP_SNAP"
  python3 - "$STEP_SNAP" <<'PY'
import json, sys, time
p = sys.argv[1]
with open(p, encoding="utf-8") as fh:
    d = json.load(fh)
mi = {{}}
with open("/proc/meminfo", encoding="utf-8") as fh:
    for ln in fh:
        if ":" not in ln:
            continue
        k, v = ln.split(":", 1)
        if k in ("MemTotal", "MemAvailable", "SwapTotal", "SwapFree"):
            mi[k] = int(v.strip().split()[0])
d["ts_unix"] = round(time.time(), 3)
if "MemAvailable" in mi:
    d["mem_available_mib"] = round(mi["MemAvailable"] / 1024.0, 1)
if "SwapTotal" in mi and "SwapFree" in mi:
    d["swap_mib"] = round(max(0.0, (mi["SwapTotal"] - mi["SwapFree"]) / 1024.0), 1)
with open(p, "w", encoding="utf-8") as fh:
    json.dump(d, fh, ensure_ascii=False, indent=2)
PY
done
"$BIN_DIR/mozart-ctl" --config "$RSTRESS/stress.toml" down
trap - EXIT
"""


def run_loopback_mode(
    args: argparse.Namespace,
    manifest: dict[str, Any],
    cases: list[dict[str, Any]],
    audio_dir: Path,
    out_dir: Path,
) -> tuple[list[dict[str, Any]], dict[str, Any], dict[str, Any] | None]:
    target = args.target
    runtime_dir = args.runtime_dir
    assets_dir = args.assets_dir
    logs_dir = out_dir / "logs"
    logs_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "interference_log.jsonl").write_text("", encoding="utf-8")

    was_active = (
        ssh_run(target, "systemctl is-active mozart.service || true", check=False).stdout.strip() == "active"
    )
    stopped_service = False
    telemetry: JetsonTelemetryCollector | None = None
    remote_work = f"/tmp/mozart-eval-loopback-{utc_compact_ts()}"
    case_results: list[dict[str, Any]] = []
    vram_stress_result: dict[str, Any] | None = None
    parse_fn_src = inspect.getsource(parse_latest_subtitle_records)

    def restore_service() -> None:
        nonlocal stopped_service
        if telemetry is not None:
            telemetry.stop()
        ssh_run(
            target,
            f"pkill -f {shlex.quote(remote_work)} >/dev/null 2>&1 || true; rm -rf {shlex.quote(remote_work)}",
            check=False,
        )
        if stopped_service and was_active:
            print("Restoring mozart.service on Jetson...", flush=True)
            ssh_run(
                target,
                """
set -euo pipefail
sudo -n systemctl start mozart.service
for _ in $(seq 1 30); do
  if [ "$(systemctl is-active mozart.service || true)" = "active" ]; then
    break
  fi
  sleep 1
done
systemctl is-active mozart.service
""",
                timeout=60.0,
                check=False,
            )
            stopped_service = False

    def handle_sig(signum: int, _frame: Any) -> None:
        raise KeyboardInterrupt(f"received signal {signum}")

    old_sigterm = signal.signal(signal.SIGTERM, handle_sig)
    old_sigint = signal.signal(signal.SIGINT, handle_sig)

    try:
        if was_active:
            print("Stopping mozart.service for exclusive loopback run...", flush=True)
            ssh_run(
                target,
                """
set -euo pipefail
sudo -n systemctl stop mozart.service
for _ in $(seq 1 40); do
  pgrep -f 'mozart-(daemon|pre|rvc|asr|tts|bridge)' >/dev/null || break
  sleep 0.25
done
""",
                timeout=45.0,
            )
            stopped_service = True

        ssh_run(target, f"mkdir -p {shlex.quote(remote_work)}/wavs")
        # Upload needed WAVs once
        uploaded: set[str] = set()
        for case in cases:
            fn = case["wav_filename"]
            if fn not in uploaded:
                scp_to_remote(target, audio_dir / fn, f"{remote_work}/wavs/{fn}")
                uploaded.add(fn)

        # Snapshot base mozart.toml
        base_toml_text = ssh_run(target, f"cat {runtime_dir}/mozart.toml").stdout
        (logs_dir / "mozart.toml").write_text(base_toml_text, encoding="utf-8")

        telemetry = JetsonTelemetryCollector(target, args.http_port, runtime_dir, out_dir)
        telemetry.start()

        for rep in range(args.repeat):
            for idx, case in enumerate(cases, 1):
                case_tag = case["id"] if args.repeat == 1 else f"{case['id']}__rep{rep}"
                case_dir = out_dir / "cases" / case_tag
                case_dir.mkdir(parents=True, exist_ok=True)
                rcase = f"{remote_work}/{case_tag}"
                rwav = f"{remote_work}/wavs/{case['wav_filename']}"
                target_lang = case["target_language"]
                print(f"[{idx}/{len(cases)}] (rep {rep+1}/{args.repeat}) loopback {case_tag} ({case['language']}->{target_lang})...", flush=True)

                remote_script = f"""
set -euo pipefail
RUNTIME_DIR={runtime_dir}
ASSETS_DIR={assets_dir}
BIN_DIR="$RUNTIME_DIR/bin"
RCASE={shlex.quote(rcase)}
RWAV={shlex.quote(rwav)}
CAP_SUB={int(args.cap_sub)}
PB_SUB={int(args.pb_sub)}
READY_TIMEOUT=90
DRAIN_TIMEOUT={int(args.drain_timeout)}

mkdir -p "$RCASE/run" "$RCASE/state"
CFG="$RCASE/loopback.toml"
SUB="$RCASE/subtitles.jsonl"
TRACE="$RCASE/turn_trace.jsonl"

python3 - "$RUNTIME_DIR/mozart.toml" "$CFG" "$RCASE/run" "$SUB" "$BIN_DIR/examples/rvc_stub" "$CAP_SUB" "$PB_SUB" {shlex.quote(target_lang)} <<'PY'
import sys, tomllib

base_path, out_path, run_dir, sub_path, rvc_stub, cap_sub, pb_sub, target_lang = sys.argv[1:]
with open(base_path, "rb") as fh:
    cfg = tomllib.load(fh)

asr_cfg = cfg.get("asr") or {{}}
tts_cfg = cfg.get("tts") or {{}}
br_cfg = cfg.get("bridge") or {{}}
pre_dsp = (cfg.get("pre") or {{}}).get("dsp") or {{}}
enh_cfg = cfg.get("enhance") or {{}}
models = br_cfg.get("models") or []

lines = [
    "[daemon]",
    'startup_mode = "broadcast"',
    f'run_dir = "{{run_dir}}"',
    "rpc_timeout_ms = 5000",
    "start_timeout_ms = 45000",
    "poll_interval_ms = 1000",
    "",
    "[process]",
    'pre_bin = "mozart-pre"',
    f'rvc_bin = "{{rvc_stub}}"',
    'asr_bin = "mozart-asr"',
    'tts_bin = "mozart-tts"',
    'bridge_bin = "mozart-bridge"',
    f'llama_bin = "{{(cfg.get("process") or {{}}).get("llama_bin", "")}}"',
    "",
    "[pre]",
    'socket = "pre.sock"',
    f'capture_device = "plughw:CARD=Loopback,DEV=1,SUBDEV={{cap_sub}}"',
    f'playback_device = "plughw:CARD=Loopback,DEV=0,SUBDEV={{pb_sub}}"',
    "capture_queue_frames = 8",
    "",
    "[pre.dsp]",
    f'denoise = {{"true" if pre_dsp.get("denoise", True) else "false"}}',
    f'gate = {{"true" if pre_dsp.get("gate", True) else "false"}}',
    'backend = "ulunas"' if pre_dsp.get("backend") == "ulunas" else 'backend = "wola"',
    "",
    "[pre.aec]",
    "enabled = false",
    "",
    "[rvc]",
    'socket = "rvc.sock"',
    'input_socket = "rvc-in.sock"',
    'output_socket = "rvc-out.sock"',
    'model_id = "demo"',
    "",
    "[asr]",
]
for k in ("model_dir", "review_model_dir"):
    if k in asr_cfg:
        lines.append(f'{{k}} = "{{asr_cfg[k]}}"')
lines.extend(["", "[tts]"])
for k in ("engine", "ort_dylib", "moss_dir", "model_dir", "reference_wav", "provider"):
    if k in tts_cfg:
        lines.append(f'{{k}} = "{{tts_cfg[k]}}"')
if enh_cfg.get("model"):
    lines.extend(["", "[enhance]", f'model = "{{enh_cfg["model"]}}"'])
lines.extend([
    "",
    "[bridge]",
    f'subtitles_path = "{{sub_path}}"',
    f'target_language = "{{target_lang}}"',
    "translate_enabled = true",
    "speech_enabled = true",
])
if br_cfg.get("llama_model_id"):
    lines.append(f'llama_model_id = "{{br_cfg["llama_model_id"]}}"')
for m in models:
    lines.append("")
    lines.append("[[bridge.models]]")
    for k, v in m.items():
        if isinstance(v, bool):
            lines.append(f'{{k}} = {{"true" if v else "false"}}')
        elif isinstance(v, (int, float)):
            lines.append(f'{{k}} = {{v}}')
        else:
            lines.append(f'{{k}} = "{{v}}"')

with open(out_path, "w", encoding="utf-8") as out:
    out.write("\\n".join(lines) + "\\n")
PY

export PATH="$BIN_DIR:$PATH"
export LD_LIBRARY_PATH="$ASSETS_DIR/lib:$ASSETS_DIR/llama${{LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}}"
export ORT_DYLIB_PATH="$ASSETS_DIR/lib/ort/libonnxruntime.so"
export MOZART_LLAMA_BIN="$ASSETS_DIR/llama/llama-server"
export MOZART_STATE_DIR="$RCASE/state"
export MOZART_ASR_TURN_TRACE="$TRACE"

AREC_PID=""
cleanup_case() {{
  "$BIN_DIR/mozart-ctl" --config "$CFG" down >/dev/null 2>&1 || true
  [ -n "$AREC_PID" ] && kill "$AREC_PID" 2>/dev/null || true
}}
trap cleanup_case EXIT

"$BIN_DIR/mozart-ctl" --config "$CFG" up

READY=0
STABLE_READY=0
for _ in $(seq 1 "$READY_TIMEOUT"); do
  if "$BIN_DIR/mozart-ctl" --config "$CFG" status --json > "$RCASE/st-poll.json" 2>/dev/null; then
    OK=$(python3 - "$RCASE/st-poll.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
procs = d.get("processes") or {{}}
roles = ("pre", "rvc", "asr", "tts", "bridge", "llama")
if all((procs.get(r) or {{}}).get("state") == "running" for r in roles):
    om = d.get("output_mode") or {{}}
    pre = d.get("pre") or {{}}
    br = d.get("bridge") or {{}}
    if (
        om.get("applied") == "broadcast"
        and om.get("phase") == "applied"
        and pre.get("playout_policy") == "broadcast_only"
        and br.get("speech_enabled") is True
    ):
        print("1")
        sys.exit(0)
print("0")
PY
)
    if [ "$OK" = "1" ]; then
      STABLE_READY=$((STABLE_READY + 1))
      if [ "$STABLE_READY" -ge 2 ]; then
        READY=1
        break
      fi
    else
      STABLE_READY=0
    fi
  else
    STABLE_READY=0
  fi
  sleep 1
done
if [ "$READY" != "1" ]; then
  echo "loopback stack failed to become ready" >&2
  [ -f "$RCASE/st-poll.json" ] && cat "$RCASE/st-poll.json" >&2 || true
  tail -n 20 "$RCASE"/run/logs/*.log >&2 2>/dev/null || true
  exit 1
fi

arecord -q -D "plughw:CARD=Loopback,DEV=1,SUBDEV=$PB_SUB" -f S16_LE -c 2 -r 48000 -t raw "$RCASE/rec.raw" &
AREC_PID=$!
aplay -q -D "plughw:CARD=Loopback,DEV=0,SUBDEV=$CAP_SUB" "$RWAV"
dd if=/dev/zero bs=192000 count=2 status=none | aplay -q -D "plughw:CARD=Loopback,DEV=0,SUBDEV=$CAP_SUB" -f S16_LE -c 2 -r 48000 -t raw

# Drain loop
STABLE=0
PREV_SIG=""
for _ in $(seq 1 "$DRAIN_TIMEOUT"); do
  if "$BIN_DIR/mozart-ctl" --config "$CFG" status --json > "$RCASE/st-wait.json" 2>/dev/null; then
    RES=$(python3 - "$RCASE/st-wait.json" "$SUB" <<'PY'
from __future__ import annotations
import json, os, sys
from typing import Any

{parse_fn_src}

st = json.load(open(sys.argv[1], encoding="utf-8"))
asr, br, tts = st["asr"], st["bridge"], st["tts"]
tq = br["translate_queue_depth"]
sq = br["speech_queue_depth"]
tts_q = tts["queue_depth"]
tts_idle = (tts["state"] == "idle")
sub_pending = 0
sub_finals = 0
if os.path.isfile(sys.argv[2]):
    records, malformed = parse_latest_subtitle_records(open(sys.argv[2], encoding="utf-8", errors="replace").read())
    sub_pending += malformed
    for u in records:
        sub_finals += 1
        r = u["latest"]
        if r.get("refinement_status") == "pending" or r.get("translation_status") == "pending":
            sub_pending += 1
sig = f"{{asr.get('finals')}}:{{br.get('translated')}}:{{tts.get('synthesized')}}:{{sub_finals}}"
ok = (asr.get("finals", 0) >= 1 and sub_finals >= asr.get("finals", 0) and tq == 0 and sq == 0 and tts_q == 0 and tts_idle and sub_pending == 0)
print(f"{{1 if ok else 0}} {{sig}}")
PY
)
    OK=$(echo "$RES" | cut -d' ' -f1)
    SIG=$(echo "$RES" | cut -d' ' -f2)
    if [ "$OK" = "1" ]; then
      if [ "$SIG" = "$PREV_SIG" ]; then
        STABLE=$((STABLE + 1))
      else
        PREV_SIG="$SIG"
        STABLE=1
      fi
      [ "$STABLE" -ge 3 ] && break
    else
      PREV_SIG=""
      STABLE=0
    fi
  fi
  sleep 1
done

kill "$AREC_PID" 2>/dev/null || true
wait "$AREC_PID" 2>/dev/null || true
AREC_PID=""

"$BIN_DIR/mozart-ctl" --config "$CFG" status --json > "$RCASE/st-final.json"
"$BIN_DIR/mozart-ctl" --config "$CFG" down
trap - EXIT
"""
                ssh_run(target, remote_script, timeout=float(args.drain_timeout) + 180.0)

                for fname in ("subtitles.jsonl", "st-final.json"):
                    if not scp_from_remote(target, f"{rcase}/{fname}", case_dir / fname):
                        raise RuntimeError(f"Failed to download required file {rcase}/{fname} from {target}")

                rec_ok = scp_from_remote(target, f"{rcase}/rec.raw", case_dir / "rec.raw")
                if not rec_ok and args.verify_scope != "subtitles":
                    print(f"Warning: rec.raw missing from {target}:{rcase}/rec.raw", file=sys.stderr)
                turn_trace_ok = scp_from_remote(target, f"{rcase}/turn_trace.jsonl", case_dir / "turn_trace.jsonl")
                missing_logs: list[str] = []
                for lname in ("asr.log", "bridge.log", "tts.log", "pre.log", "llama.log"):
                    if not scp_from_remote(target, f"{rcase}/run/logs/{lname}", case_dir / "logs" / lname):
                        missing_logs.append(lname)

                verify_cmd = [
                    sys.executable,
                    str(VERIFY_LANGUAGE_RUN_PATH),
                    str(case_dir),
                    "--mode",
                    "smoke",
                    "--scope",
                    args.verify_scope,
                    "--out-json",
                    str(case_dir / "verify.json"),
                ]
                if case.get("short_response"):
                    verify_cmd.append("--short-response")
                verify_proc = subprocess.run(verify_cmd, capture_output=True, text=True, check=False)
                if verify_proc.returncode not in (0, 1) or not (case_dir / "verify.json").is_file():
                    raise RuntimeError(
                        f"verify-language-run.py failed for {case_tag} (rc={verify_proc.returncode}): "
                        f"{verify_proc.stderr.strip() or verify_proc.stdout.strip()}"
                    )

                st_final_local = json.loads((case_dir / "st-final.json").read_text(encoding="utf-8"))
                case_metric = evaluate_case_metrics(
                    case,
                    case_dir / "subtitles.jsonl",
                    None,
                    st_final_local,
                    turn_trace_path=(case_dir / "turn_trace.jsonl") if turn_trace_ok else None,
                    verify_json_path=case_dir / "verify.json",
                    isolated_counters=True,
                )
                if case_metric.get("verify_language_run") is not None:
                    case_metric["verify_language_run"]["exit_code"] = verify_proc.returncode
                if missing_logs:
                    case_metric["missing_logs"] = missing_logs
                case_metric["repeat_index"] = rep
                case_metric["tag"] = args.tag
                case_results.append(case_metric)
                acc = case_metric["asr_accuracy"]
                seg = case_metric["segmentation"]
                print(
                    f"    -> finals={seg['segment_count']} (exp={seg['expected_segment_count']}), "
                    f"{acc['metric'].upper()}={acc['rate']:.3f}, "
                    f"hyp={case_metric['hypothesis_text'][:60]!r}",
                    flush=True,
                )

        if args.vram_stress:
            print(f"Running --vram-stress mode cycling ({' -> '.join(VRAM_STRESS_MODES)})...", flush=True)
            stress_toml = patch_stress_toml(
                base_toml_text,
                f"{remote_work}/vram_stress/run",
                f"{remote_work}/vram_stress/subtitles.jsonl",
                int(args.cap_sub),
                int(args.pb_sub),
            )
            stress_script = build_vram_stress_remote_script(
                runtime_dir, assets_dir, remote_work, stress_toml
            )
            ssh_run(target, stress_script, timeout=300.0)
            step_records: list[tuple[int, str, dict[str, Any]]] = []
            for step_idx, mode in enumerate(VRAM_STRESS_MODES, 1):
                local_snap = logs_dir / f"vram_stress_step_{step_idx}_{mode}.json"
                if not scp_from_remote(target, f"{remote_work}/vram_stress/st_step_{step_idx}_{mode}.json", local_snap):
                    raise RuntimeError(f"Failed to download vram-stress snapshot st_step_{step_idx}_{mode}.json from {target}")
                step_records.append((step_idx, mode, json.loads(local_snap.read_text(encoding="utf-8"))))
            with telemetry._lock:
                tel_samples = list(telemetry.samples)
            vram_stress_result = verify_vram_stress_steps(step_records, telemetry_samples=tel_samples)

    finally:
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        try:
            restore_service()
        finally:
            signal.signal(signal.SIGTERM, old_sigterm)
            signal.signal(signal.SIGINT, old_sigint)

    vram_summary = telemetry.summarize() if telemetry is not None else {"sample_count": 0}
    return case_results, vram_summary, vram_stress_result


def summarize_case_subset(case_results: list[dict[str, Any]]) -> dict[str, Any]:
    cers = [c["asr_accuracy"]["rate"] for c in case_results if c["asr_accuracy"]["metric"] == "cer"]
    wers = [c["asr_accuracy"]["rate"] for c in case_results if c["asr_accuracy"]["metric"] == "wer"]
    ters = [c["asr_accuracy"]["rate"] for c in case_results if c["asr_accuracy"]["metric"] == "ter"]
    all_err = [c["asr_accuracy"]["rate"] for c in case_results]

    premature_rates = [c["segmentation"]["premature_split_rate"] for c in case_results]
    over_merge_rates = [c["segmentation"]["over_merge_rate"] for c in case_results]
    unfin_rates = [c["segmentation"]["unfinished_tail_rate"] for c in case_results if c["segmentation"]["unfinished_tail_rate"] is not None]
    short_rates = [
        c["segmentation"]["short_frag_rate"]
        for c in case_results
        if c["segmentation"]["short_frag_rate"] is not None and not c["short_response"]
    ]
    qc_rates = [c["translation_qc"]["qc_pass_rate"] for c in case_results if c["translation_qc"]["qc_pass_rate"] is not None]
    mt_p50s = [c["translation_qc"]["translate_ms_p50"] for c in case_results if c["translation_qc"]["translate_ms_p50"] is not None]
    mt_p95s = [c["translation_qc"]["translate_ms_p95"] for c in case_results if c["translation_qc"]["translate_ms_p95"] is not None]
    f2mt_p50s = [c["translation_qc"]["final_to_mt_p50_ms"] for c in case_results if c["translation_qc"]["final_to_mt_p50_ms"] is not None]
    f2mt_p95s = [c["translation_qc"]["final_to_mt_p95_ms"] for c in case_results if c["translation_qc"]["final_to_mt_p95_ms"] is not None]

    total_finals = sum(c["segmentation"]["segment_count"] for c in case_results)
    total_expected = sum(c["segmentation"]["expected_segment_count"] for c in case_results)
    total_over_10s = sum((c["segmentation"]["under_split_over_10s_count"] or 0) for c in case_results)
    total_completed_mt = sum(c["translation_qc"]["completed"] for c in case_results)
    total_failed_mt = sum(c["translation_qc"]["failed"] for c in case_results)
    total_skipped_mt = sum(c["translation_qc"]["skipped"] for c in case_results)
    total_echoed_mt = sum(c["translation_qc"].get("echoed_mt", 0) for c in case_results)
    total_mismatch_mt = sum(c["translation_qc"].get("target_mismatch_count", 0) for c in case_results)
    total_tts_synth = sum((c["pipeline_health"]["tts_synthesized_delta"] or 0) for c in case_results)
    total_tts_skip = sum((c["pipeline_health"]["tts_skipped_delta"] or 0) for c in case_results)
    total_tts_fail = sum((c["pipeline_health"]["tts_failed_delta"] or 0) for c in case_results)
    total_underruns = sum((c["pipeline_health"]["pre_playback_underruns_delta"] or 0) for c in case_results)
    total_ring_drop = sum((c["pipeline_health"]["asr_ring_dropped_delta"] or 0) for c in case_results)
    total_aec_resets = sum((c["pipeline_health"]["aec_resets_delta"] or 0) for c in case_results)
    total_aec_clips = sum((c["pipeline_health"]["aec_capture_clips_delta"] or 0) for c in case_results)

    return {
        "case_count": len(case_results),
        "total_finals": total_finals,
        "total_expected_segments": total_expected,
        "segment_count_ratio": round(total_finals / total_expected, 3) if total_expected > 0 else None,
        "zh_cer_mean": round(sum(cers) / len(cers), 4) if cers else None,
        "en_wer_mean": round(sum(wers) / len(wers), 4) if wers else None,
        "mixed_ter_mean": round(sum(ters) / len(ters), 4) if ters else None,
        "overall_error_rate_mean": round(sum(all_err) / len(all_err), 4) if all_err else None,
        "premature_split_rate_mean": round(sum(premature_rates) / len(premature_rates), 4) if premature_rates else None,
        "over_merge_rate_mean": round(sum(over_merge_rates) / len(over_merge_rates), 4) if over_merge_rates else None,
        "unfinished_tail_rate_mean": round(sum(unfin_rates) / len(unfin_rates), 4) if unfin_rates else None,
        "short_frag_rate_mean_non_short": round(sum(short_rates) / len(short_rates), 4) if short_rates else None,
        "under_split_over_10s_total": total_over_10s,
        "qc_pass_rate_mean": round(sum(qc_rates) / len(qc_rates), 4) if qc_rates else None,
        "translation_completed_total": total_completed_mt,
        "translation_failed_total": total_failed_mt,
        "translation_skipped_total": total_skipped_mt,
        "translation_echoed_total": total_echoed_mt,
        "translation_target_mismatch_total": total_mismatch_mt,
        "translate_ms_p50_median": round(median(mt_p50s), 1) if mt_p50s else None,
        "translate_ms_p95_max": round(max(mt_p95s), 1) if mt_p95s else None,
        "final_to_mt_p50_ms_median": round(median(f2mt_p50s), 1) if f2mt_p50s else None,
        "final_to_mt_p95_ms_max": round(max(f2mt_p95s), 1) if f2mt_p95s else None,
        "tts_synthesized_total": total_tts_synth,
        "tts_skipped_total": total_tts_skip,
        "tts_failed_total": total_tts_fail,
        "pre_playback_underruns_total": total_underruns,
        "asr_ring_dropped_total": total_ring_drop,
        "aec_resets_total": total_aec_resets,
        "aec_capture_clips_total": total_aec_clips,
    }


def aggregate_metrics(case_results: list[dict[str, Any]], vram_summary: dict[str, Any]) -> dict[str, Any]:
    overall = summarize_case_subset(case_results)
    clean_cases = [c for c in case_results if normalize_case_condition(c)[0] == "clean"]
    interfered_cases = [c for c in case_results if normalize_case_condition(c)[0] != "clean"]

    by_condition = {
        "clean": summarize_case_subset(clean_cases),
        "interfered": summarize_case_subset(interfered_cases),
    }

    groups: dict[str, list[dict[str, Any]]] = {}
    for c in case_results:
        _, itype = normalize_case_condition(c)
        groups.setdefault(itype, []).append(c)

    ordered_types = sorted(groups.keys(), key=lambda k: (0 if k == "none" else 1, k))
    by_interference_type = {k: summarize_case_subset(groups[k]) for k in ordered_types}

    return {
        **overall,
        "by_condition": by_condition,
        "by_interference_type": by_interference_type,
        "vram_telemetry": vram_summary,
    }


def render_report_md(
    meta: dict[str, Any],
    agg: dict[str, Any],
    cases: list[dict[str, Any]],
    vram_stress: dict[str, Any] | None = None,
) -> str:
    vram = agg.get("vram_telemetry") or {}
    by_cond = agg.get("by_condition") or {}
    clean_agg = by_cond.get("clean") or {}
    interf_agg = by_cond.get("interfered") or {}
    by_itype = agg.get("by_interference_type") or {}
    thresh_int = int(VRAM_SAFE_THRESHOLD_MIB)

    def fmt(val: Any, suffix: str = "") -> str:
        return f"{val}{suffix}" if val is not None else "n/a"

    lines = [
        f"# Mozart Evaluation Report — {meta['phase']} ({meta['iter']})",
        "",
        f"- Timestamp (UTC): `{meta['started_utc']}`",
        f"- Mode: `{meta['mode']}` | Tag: `{meta['tag']}` | Target: `{meta['target']}`",
        f"- Cases evaluated: `{agg['case_count']}` (clean: `{clean_agg.get('case_count', 0)}`, interfered: `{interf_agg.get('case_count', 0)}`) | Total ASR finals: `{agg['total_finals']}` (expected `{agg['total_expected_segments']}`)",
    ]
    live_br_lang = meta.get("live_bridge_target_language")
    if meta.get("mode") == "acoustic" and (live_br_lang == "en" or agg.get("translation_target_mismatch_total", 0) > 0):
        lines.append(
            f"- Note: Live acoustic `mozart.service` runs with `[bridge].target_language = \"{live_br_lang or 'en'}\"` "
            "(service config is not modified in acoustic mode); `en->zh` cases therefore echo English (`zh == en`, `translate_ms == 0`) "
            "and are counted under `echoed_mt` / `target_mismatch_count`."
        )
    lines.extend([
        "",
        "## Aggregate Metrics",
        "",
        "| Metric | Value |",
        "|---|---|",
        f"| ZH CER (mean) | `{agg['zh_cer_mean']}` |",
        f"| EN WER (mean) | `{agg['en_wer_mean']}` |",
        f"| Mixed TER (mean) | `{agg['mixed_ter_mean']}` |",
        f"| Premature split rate (mean) | `{agg['premature_split_rate_mean']}` |",
        f"| Over-merge rate (mean) | `{agg['over_merge_rate_mean']}` |",
        f"| Unfinished tail rate (mean) | `{agg['unfinished_tail_rate_mean']}` |",
        f"| QC pass rate (mean) | `{agg['qc_pass_rate_mean']}` |",
        f"| Translations (ok/fail/skip) | `{agg['translation_completed_total']}/{agg['translation_failed_total']}/{agg['translation_skipped_total']}` |",
        f"| MT echoed / target mismatch | `{agg.get('translation_echoed_total', 0)} / {agg.get('translation_target_mismatch_total', 0)}` |",
        f"| `translate_ms` p50 / p95 max | `{agg['translate_ms_p50_median']} / {agg['translate_ms_p95_max']} ms` |",
        f"| `final_to_mt` p50 / p95 max | `{agg['final_to_mt_p50_ms_median']} / {agg['final_to_mt_p95_ms_max']} ms` |",
        f"| TTS (synth/skip/fail) | `{agg['tts_synthesized_total']}/{agg['tts_skipped_total']}/{agg['tts_failed_total']}` |",
        f"| `asr_ring_dropped` / `playback_underruns` | `{agg['asr_ring_dropped_total']} / {agg['pre_playback_underruns_total']}` |",
        f"| `aec_resets` / `aec_capture_clips` | `{agg['aec_resets_total']} / {agg['aec_capture_clips_total']}` |",
        f"| `MemAvailable` min / max (MiB) | `{vram.get('mem_available_min_mib')} / {vram.get('mem_available_max_mib')}` (`>= {thresh_int}`: `{vram.get('mem_available_above_700_mib')}`) |",
        f"| `MemUsed` start -> end (growth MiB) | `{vram.get('mem_used_start_mib')} -> {vram.get('mem_used_end_mib')}` (`{vram.get('mem_growth_mib')}`) |",
        f"| `Swap` max (MiB) / GPU load max | `{vram.get('swap_used_max_mib')} MiB` / `{vram.get('gpu_load_pct_max')}%` |",
        "",
        "## Clean Baseline vs. Interfered Breakdown",
        "",
        "| Metric | Clean Baseline | Interfered / Perturbed |",
        "|---|---|---|",
        f"| Cases | `{clean_agg.get('case_count', 0)}` | `{interf_agg.get('case_count', 0)}` |",
        f"| ASR finals / expected (ratio) | `{clean_agg.get('total_finals', 0)}/{clean_agg.get('total_expected_segments', 0)}` (`{fmt(clean_agg.get('segment_count_ratio'))}`) | `{interf_agg.get('total_finals', 0)}/{interf_agg.get('total_expected_segments', 0)}` (`{fmt(interf_agg.get('segment_count_ratio'))}`) |",
        f"| ZH CER (mean) | `{fmt(clean_agg.get('zh_cer_mean'))}` | `{fmt(interf_agg.get('zh_cer_mean'))}` |",
        f"| EN WER (mean) | `{fmt(clean_agg.get('en_wer_mean'))}` | `{fmt(interf_agg.get('en_wer_mean'))}` |",
        f"| Mixed TER (mean) | `{fmt(clean_agg.get('mixed_ter_mean'))}` | `{fmt(interf_agg.get('mixed_ter_mean'))}` |",
        f"| Overall error rate (mean) | `{fmt(clean_agg.get('overall_error_rate_mean'))}` | `{fmt(interf_agg.get('overall_error_rate_mean'))}` |",
        f"| Premature split rate (mean) | `{fmt(clean_agg.get('premature_split_rate_mean'))}` | `{fmt(interf_agg.get('premature_split_rate_mean'))}` |",
        f"| Over-merge rate (mean) | `{fmt(clean_agg.get('over_merge_rate_mean'))}` | `{fmt(interf_agg.get('over_merge_rate_mean'))}` |",
        f"| Under-split >10s count | `{clean_agg.get('under_split_over_10s_total', 0)}` | `{interf_agg.get('under_split_over_10s_total', 0)}` |",
        f"| QC pass rate (mean) | `{fmt(clean_agg.get('qc_pass_rate_mean'))}` | `{fmt(interf_agg.get('qc_pass_rate_mean'))}` |",
        f"| Translations (ok/fail/skip) | `{clean_agg.get('translation_completed_total', 0)}/{clean_agg.get('translation_failed_total', 0)}/{clean_agg.get('translation_skipped_total', 0)}` | `{interf_agg.get('translation_completed_total', 0)}/{interf_agg.get('translation_failed_total', 0)}/{interf_agg.get('translation_skipped_total', 0)}` |",
        f"| MT echoed / target mismatch | `{clean_agg.get('translation_echoed_total', 0)} / {clean_agg.get('translation_target_mismatch_total', 0)}` | `{interf_agg.get('translation_echoed_total', 0)} / {interf_agg.get('translation_target_mismatch_total', 0)}` |",
        f"| `translate_ms` p50 / p95 max | `{fmt(clean_agg.get('translate_ms_p50_median'))} / {fmt(clean_agg.get('translate_ms_p95_max'), ' ms')}` | `{fmt(interf_agg.get('translate_ms_p50_median'))} / {fmt(interf_agg.get('translate_ms_p95_max'), ' ms')}` |",
        "",
        "## Breakdown by Interference Type",
        "",
        "| Interference Type | Cases | Finals/Exp (Ratio) | ZH CER | EN WER | Overall Err | Premature | OverMerge | >10s | QC Pass | MT (ok/fail/skip) | Echo/Mismatch | `translate_ms` p50 / p95 |",
        "|---|---|---|---|---|---|---|---|---|---|---|---|---|",
    ])
    for itype, sub in by_itype.items():
        lines.append(
            f"| `{itype}` | {sub['case_count']} | "
            f"{sub['total_finals']}/{sub['total_expected_segments']} ({fmt(sub.get('segment_count_ratio'))}) | "
            f"{fmt(sub.get('zh_cer_mean'))} | {fmt(sub.get('en_wer_mean'))} | {fmt(sub.get('overall_error_rate_mean'))} | "
            f"{fmt(sub.get('premature_split_rate_mean'))} | {fmt(sub.get('over_merge_rate_mean'))} | "
            f"{sub.get('under_split_over_10s_total', 0)} | {fmt(sub.get('qc_pass_rate_mean'))} | "
            f"{sub['translation_completed_total']}/{sub['translation_failed_total']}/{sub['translation_skipped_total']} | "
            f"{sub.get('translation_echoed_total', 0)}/{sub.get('translation_target_mismatch_total', 0)} | "
            f"{fmt(sub.get('translate_ms_p50_median'))} / {fmt(sub.get('translate_ms_p95_max'), ' ms')} |"
        )
    if vram_stress is not None:
        lines.extend([
            "",
            "## VRAM Stress Mode Cycling",
            "",
            f"- Passed: `{vram_stress.get('passed')}` ({vram_stress.get('step_count', 0)} steps)",
            "",
            "| Step | Expected Mode | Applied | Phase | RVC State | TTS Loaded | MemAvail (MiB) | Swap (MiB) | Services Active | Restarts | Last Error | Passed |",
            "|---|---|---|---|---|---|---|---|---|---|---|---|",
        ])
        for s in vram_stress.get("steps", []):
            lines.append(
                f"| {s.get('step')} | `{s.get('expected_mode')}` | `{s.get('applied')}` | "
                f"`{s.get('phase')}` | `{s.get('rvc_state')}` | `{s.get('tts_model_loaded')}` | "
                f"`{fmt(s.get('mem_available_mib'))}` | `{fmt(s.get('swap_mib'))}` | "
                f"`{s.get('services_active')}` | `{s.get('restarts_total')}` | "
                f"`{s.get('last_error')}` | `{s.get('passed')}` |"
            )
    lines.extend([
        "",
        "## Per-Case Results",
        "",
        "| Case | Cond | Interf Type | Cat | Lang | Finals (Exp) | Err Rate | Premature | OverMerge | MT (ok/tot/echo/mismatch) | Underrun/RingDrop |",
        "|---|---|---|---|---|---|---|---|---|---|---|",
    ])
    for c in cases:
        acc = c["asr_accuracy"]
        seg = c["segmentation"]
        tq = c["translation_qc"]
        ph = c["pipeline_health"]
        lines.append(
            f"| `{c['case_id']}` | `{c.get('condition', 'clean')}` | `{c.get('interference_type', 'none')}` | `{c['category']}` | `{c['language']}->{c['target_language']}` | "
            f"{seg['segment_count']} ({seg['expected_segment_count']}) | "
            f"{acc['metric'].upper()}={acc['rate']:.3f} | "
            f"{seg['premature_split_rate']:.2f} | {seg['over_merge_rate']:.2f} | "
            f"{tq['completed']}/{seg['segment_count']}/{tq.get('echoed_mt', 0)}/{tq.get('target_mismatch_count', 0)} | "
            f"{ph['pre_playback_underruns_delta']}/{ph['asr_ring_dropped_delta']} |"
        )
    lines.extend(["", "## Per-Case Reference vs Hypothesis", ""])
    for c in cases:
        lines.extend(
            [
                f"### `{c['case_id']}` [{c.get('condition', 'clean')}/{c.get('interference_type', 'none')}] ({c['asr_accuracy']['metric'].upper()}={c['asr_accuracy']['rate']:.3f})",
                f"- **Ref**: {c['reference_text']}",
                f"- **ASR (refined)**: {c['hypothesis_text']}",
                f"- **ASR (online)**: {c['online_hypothesis_text']}",
                f"- **MT**: {c['translation_text']}",
                "",
            ]
        )
    return "\n".join(lines)


def recompute_run_dir(run_dir: Path) -> int:
    snap_path = run_dir / "manifest_snapshot.json"
    if not snap_path.is_file():
        print(f"Error: missing {snap_path}", file=sys.stderr)
        return 2
    snapshot = json.loads(snap_path.read_text(encoding="utf-8"))
    old_metrics_path = run_dir / "metrics.json"
    old_metrics = json.loads(old_metrics_path.read_text(encoding="utf-8")) if old_metrics_path.is_file() else {}
    old_meta = old_metrics.get("meta") or {}
    old_cases_map: dict[tuple[str, int], dict[str, Any]] = {}
    for oc in old_metrics.get("cases") or []:
        old_cases_map[(str(oc.get("case_id")), int(oc.get("repeat_index", 0)))] = oc

    mode = str(snapshot.get("mode") or old_meta.get("mode") or "acoustic")
    isolated_counters = mode == "loopback"
    cases_by_id = {c["id"]: c for c in resolve_manifest_cases(snapshot["manifest"])}
    selected_ids = snapshot.get("selected_case_ids") or list(cases_by_id.keys())
    cases_dir = run_dir / "cases"

    case_results: list[dict[str, Any]] = []
    for cid in selected_ids:
        case = cases_by_id.get(cid)
        if case is None:
            continue
        direct_dir = cases_dir / cid
        matched_dirs: list[tuple[int, Path]] = []
        if direct_dir.is_dir():
            matched_dirs.append((0, direct_dir))
        elif cases_dir.is_dir():
            rep_dirs: list[tuple[int, Path]] = []
            for p in cases_dir.iterdir():
                if p.is_dir() and p.name.startswith(f"{cid}__rep"):
                    try:
                        rep_idx = int(p.name.split("__rep", 1)[1])
                    except ValueError:
                        continue
                    rep_dirs.append((rep_idx, p))
            matched_dirs.extend(sorted(rep_dirs, key=lambda x: x[0]))

        for rep_idx, cdir in matched_dirs:
            st_start_path = cdir / "st-start.json"
            st_final_path = cdir / "st-final.json"
            st_start = json.loads(st_start_path.read_text(encoding="utf-8")) if st_start_path.is_file() else None
            st_final = json.loads(st_final_path.read_text(encoding="utf-8")) if st_final_path.is_file() else None
            cm = evaluate_case_metrics(
                case,
                cdir / "subtitles.jsonl",
                st_start,
                st_final,
                turn_trace_path=cdir / "turn_trace.jsonl",
                verify_json_path=cdir / "verify.json",
                isolated_counters=isolated_counters,
            )
            cm["repeat_index"] = rep_idx
            cm["tag"] = snapshot.get("tag") or old_meta.get("tag") or "clean"
            oc = old_cases_map.get((cid, rep_idx)) or {}
            for k in ("t_play_start", "t_play_end", "play_wall_s", "drained", "drain_error", "missing_logs"):
                if k in oc:
                    cm[k] = oc[k]
            if cm.get("verify_language_run") is not None:
                old_vlr = oc.get("verify_language_run")
                if isinstance(old_vlr, dict) and "exit_code" in old_vlr:
                    cm["verify_language_run"]["exit_code"] = old_vlr["exit_code"]
                elif isinstance(cm["verify_language_run"].get("passed"), bool):
                    cm["verify_language_run"]["exit_code"] = 0 if cm["verify_language_run"]["passed"] else 1
            case_results.append(cm)

    samples: list[dict[str, Any]] = []
    mem_path = run_dir / "telemetry_mem.jsonl"
    if mem_path.is_file():
        for ln in mem_path.read_text(encoding="utf-8", errors="replace").splitlines():
            ln = ln.strip()
            if not ln:
                continue
            try:
                samples.append(json.loads(ln))
            except json.JSONDecodeError:
                continue
    vram_summary = summarize_telemetry_samples(samples)

    vram_stress: dict[str, Any] | None = None
    logs_dir = run_dir / "logs"
    if logs_dir.is_dir():
        step_files: list[tuple[int, str, Path]] = []
        for p in logs_dir.iterdir():
            m = re.match(r"^vram_stress_step_(\d+)_([a-z]+)\.json$", p.name)
            if m and p.is_file():
                step_files.append((int(m.group(1)), m.group(2), p))
        if step_files:
            step_files.sort(key=lambda x: x[0])
            step_records = [
                (idx, mode_name, json.loads(path.read_text(encoding="utf-8")))
                for idx, mode_name, path in step_files
            ]
            vram_stress = verify_vram_stress_steps(step_records, telemetry_samples=samples)

    meta: dict[str, Any] = {
        "started_utc": old_meta.get("started_utc") or snapshot.get("started_utc") or utc_now_iso(),
        "finished_utc": old_meta.get("finished_utc") or utc_now_iso(),
        "recomputed_utc": utc_now_iso(),
        "mode": mode,
        "phase": old_meta.get("phase") or snapshot.get("phase") or ("phase1-acoustic" if mode == "acoustic" else "phase2-loopback"),
        "iter": old_meta.get("iter") or snapshot.get("iter") or "recompute",
        "tag": old_meta.get("tag") or snapshot.get("tag") or "clean",
        "target": old_meta.get("target") or snapshot.get("target") or "",
        "git_sha": old_meta.get("git_sha") or snapshot.get("git_sha") or "",
    }
    toml_snap = logs_dir / "mozart.toml"
    if mode == "acoustic" and toml_snap.is_file():
        meta["live_bridge_target_language"] = extract_live_bridge_target_language(
            toml_snap.read_text(encoding="utf-8", errors="replace")
        )

    agg = aggregate_metrics(case_results, vram_summary)
    full_metrics: dict[str, Any] = {
        "meta": meta,
        "aggregate": agg,
        "cases": case_results,
    }
    if vram_stress is not None:
        full_metrics["vram_stress"] = vram_stress

    (run_dir / "metrics.json").write_text(json.dumps(full_metrics, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    (run_dir / "report.md").write_text(
        render_report_md(meta, agg, case_results, vram_stress=vram_stress) + "\n",
        encoding="utf-8",
    )
    print(f"Recomputed metrics & report -> {run_dir}", flush=True)
    return 0


def parse_args() -> argparse.Namespace:
    p = argparse.ArgumentParser(description="Mozart end-to-end backend & VRAM evaluation harness")
    p.add_argument("--mode", choices=["acoustic", "loopback"], default="", help="Execution mode (required unless --recompute)")
    p.add_argument("--recompute", default="", help="Offline recompute metrics.json and report.md from an existing run_dir")
    p.add_argument("--target", default=os.environ.get("MOZART_JETSON", ""), help="SSH target (or MOZART_JETSON)")
    p.add_argument("--manifest", default=str(DEFAULT_MANIFEST), help="Path to manifest JSON")
    p.add_argument("--audio-dir", default=str(DEFAULT_AUDIO_DIR), help="Directory containing generated WAVs")
    p.add_argument("--out-dir", default="", help="Explicit output directory")
    p.add_argument("--phase", default="", help="Phase label (default derived from --mode)")
    p.add_argument("--iter", default="baseline", help="Iteration tag (e.g. baseline, iter0, m1_smoke)")
    p.add_argument("--case", action="append", default=[], help="Filter to specific case ID(s)")
    p.add_argument("--repeat", type=int, default=1, help="Number of passes per case")
    p.add_argument("--tag", default="clean", help="Environment tag (e.g. clean, noisy)")
    p.add_argument("--pid-file", default="", help="PID lockfile path (for clean phase2 handoff)")
    p.add_argument("--drain-timeout", type=int, default=45, help="Max seconds to wait for queue drain per case")
    p.add_argument("--inter-case-gap", type=float, default=2.0, help="Seconds between cases in acoustic mode")
    p.add_argument("--cap-sub", type=int, default=4, help="snd-aloop capture subdevice in loopback mode")
    p.add_argument("--pb-sub", type=int, default=5, help="snd-aloop playback subdevice in loopback mode")
    p.add_argument("--http-port", type=int, default=DEFAULT_HTTP_PORT, help="web-adapter HTTP port on Jetson")
    p.add_argument("--runtime-dir", default=DEFAULT_RUNTIME_DIR, help="Jetson runtime directory")
    p.add_argument("--assets-dir", default=DEFAULT_ASSETS_DIR, help="Jetson assets directory")
    p.add_argument("--verify-scope", choices=["full", "subtitles"], default="full", help="verify-language-run.py scope in loopback mode")
    p.add_argument("--vram-stress", action="store_true", help="Run direct/rvc/broadcast VRAM stress cycle in loopback mode")
    return p.parse_args()


def main() -> int:
    args = parse_args()
    if args.recompute:
        return recompute_run_dir(Path(args.recompute).resolve())

    if not args.mode:
        print("Error: --mode is required unless --recompute is specified", file=sys.stderr)
        return 2
    if not args.target:
        print("Error: --target or MOZART_JETSON is required", file=sys.stderr)
        return 2

    audio_dir = Path(args.audio_dir).resolve()
    resolved_cand = audio_dir / "manifest_resolved.json"
    manifest_path = resolved_cand if resolved_cand.is_file() and args.manifest == str(DEFAULT_MANIFEST) else Path(args.manifest).resolve()
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))

    cases = resolve_manifest_cases(manifest)
    if args.case:
        wanted = {item.strip() for arg in args.case for item in arg.split(",") if item.strip()}
        cases = [c for c in cases if c["id"] in wanted]
        if not cases:
            print(f"Error: no matching cases for {args.case}", file=sys.stderr)
            return 2

    phase = args.phase or ("phase1-acoustic" if args.mode == "acoustic" else "phase2-loopback")
    out_dir = Path(args.out_dir).resolve() if args.out_dir else (DEFAULT_OUT_ROOT / f"{utc_compact_ts()}_{phase}_{args.iter}")
    out_dir.mkdir(parents=True, exist_ok=True)

    if args.pid_file:
        pid_path = Path(args.pid_file).resolve()
    elif args.mode == "acoustic":
        pid_path = out_dir.parent / ".phase1_acoustic.pid"
    else:
        pid_path = out_dir / ".eval_pipeline.pid"
    pid_path.parent.mkdir(parents=True, exist_ok=True)
    pid_path.write_text(f"{os.getpid()}\n", encoding="utf-8")

    started_utc = utc_now_iso()
    repo_root = Path(__file__).resolve().parents[1]
    git_sha = subprocess.run(["git", "-C", str(repo_root), "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()
    git_dirty = bool(subprocess.run(["git", "-C", str(repo_root), "status", "--porcelain"], capture_output=True, text=True).stdout.strip())

    snapshot = {
        "started_utc": started_utc,
        "mode": args.mode,
        "phase": phase,
        "iter": args.iter,
        "tag": args.tag,
        "target": args.target,
        "git_sha": git_sha,
        "git_dirty": git_dirty,
        "manifest_path": str(manifest_path),
        "audio_dir": str(audio_dir),
        "selected_case_ids": [c["id"] for c in cases],
        "manifest": manifest,
    }
    (out_dir / "manifest_snapshot.json").write_text(json.dumps(snapshot, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

    try:
        vram_stress: dict[str, Any] | None = None
        if args.mode == "acoustic":
            case_results, vram_summary = run_acoustic_mode(args, manifest, cases, audio_dir, out_dir)
        else:
            case_results, vram_summary, vram_stress = run_loopback_mode(args, manifest, cases, audio_dir, out_dir)

        agg = aggregate_metrics(case_results, vram_summary)
        meta: dict[str, Any] = {
            "started_utc": started_utc,
            "finished_utc": utc_now_iso(),
            "mode": args.mode,
            "phase": phase,
            "iter": args.iter,
            "tag": args.tag,
            "target": args.target,
            "git_sha": git_sha,
        }
        toml_snap = out_dir / "logs" / "mozart.toml"
        if args.mode == "acoustic" and toml_snap.is_file():
            meta["live_bridge_target_language"] = extract_live_bridge_target_language(
                toml_snap.read_text(encoding="utf-8", errors="replace")
            )

        full_metrics: dict[str, Any] = {
            "meta": meta,
            "aggregate": agg,
            "cases": case_results,
        }
        if vram_stress is not None:
            full_metrics["vram_stress"] = vram_stress

        (out_dir / "metrics.json").write_text(json.dumps(full_metrics, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        (out_dir / "report.md").write_text(
            render_report_md(meta, agg, case_results, vram_stress=vram_stress) + "\n",
            encoding="utf-8",
        )
        print(f"Evaluation complete -> {out_dir}", flush=True)
        if vram_stress is not None and not vram_stress.get("passed", False):
            print("Error: --vram-stress verification failed", file=sys.stderr)
            return 1
        return 0
    finally:
        try:
            if pid_path.is_file() and pid_path.read_text(encoding="utf-8").strip() == str(os.getpid()):
                pid_path.unlink()
        except OSError:
            pass


if __name__ == "__main__":
    sys.exit(main())
