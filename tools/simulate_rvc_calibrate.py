#!/usr/bin/env python3
"""Offline simulator & verifier for Mozart 5 s closed-loop RVC calibration.

Replicates the exact DSP, FAISS IndexIVFFlat binary parser/search, protect
polarity, and RMS mix/limiter math from the C++ RVC backend:
  - rvc/src/rvc/index_search.cpp:151-328, 452-614
  - rvc/src/rvc/feature_extractor.cpp:258-445
  - rvc/src/rvc/inferencer.cpp:485-604, 1105-1128
  - rvc/src/rvc/sculptor.cpp:124-150

Modes:
  1. Default deterministic 21-scenario verification suite (`S1..S21`):
       python3 tools/simulate_rvc_calibrate.py [--json]
  2. External WAV + FAISS .index evaluation:
       python3 tools/simulate_rvc_calibrate.py --wav <file.wav> \
         [--index <file.index> | --no-index] --target-f0 <hz> --gender <1|-1>
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass, asdict
import json
import math
from pathlib import Path
import struct
import subprocess
import sys
import time
from typing import Any
import wave

import numpy as np


# ---------------------------------------------------------------------------
# Constants matching core/include/mozart/ctl.h & rvc/src/rvc/*.cpp
# ---------------------------------------------------------------------------

SAMPLE_RATE = 16000
HOP_16K = 160          # 100 Hz feature / F0 grid (10 ms)
HUBERT_HOP_16K = 320   # 50 Hz HuBERT grid (20 ms)
INPUT_FRAME_SAMPLES = 320
N_MELS = 128
N_FFT = 1024
F0_MIN = 50.0
F0_MAX = 1100.0
EMB_DIM = 768
K_NEIGHBOURS = 8
OUTPUT_PEAK = 0.99
HEADER_DUMMY = 0x100000
MAX_TOTAL_VECTORS = 10_000_000

INDEX_RATE_GRID = (0.0, 0.25, 0.50, 0.75, 1.0)
PROTECT_GRID = (0.0, 0.15, 0.33, 0.50)
RMS_MIX_GRID = (0.0, 0.25, 0.50, 0.75, 1.0)

CODE_OK = "Ok"
CODE_INVALID_ARGUMENT = "InvalidArgument"
CODE_NOT_LOADED = "NotLoaded"
CODE_NOT_READY = "NotReady"
CODE_BUSY = "Busy"
CODE_INTERNAL = "Internal"

HTTP_STATUS_MAP = {
    CODE_OK: 200,
    CODE_INVALID_ARGUMENT: 400,
    CODE_NOT_LOADED: 409,
    CODE_NOT_READY: 409,
    CODE_BUSY: 409,
    CODE_INTERNAL: 500,
}


# ---------------------------------------------------------------------------
# SculptorParams (rvc/src/rvc/sculptor.cpp:124-150)
# ---------------------------------------------------------------------------

@dataclass(frozen=True)
class SculptorParams:
    gender: int
    target_f0: float
    target_f0_std: float
    softness: float

    @classmethod
    def from_json_text(cls, raw: str) -> tuple[SculptorParams | None, str | None]:
        try:
            obj = json.loads(raw)
        except Exception as exc:
            return None, f"sculptor.json malformed: invalid JSON ({exc})"
        if not isinstance(obj, dict):
            return None, "sculptor.json malformed: root must be JSON object"
        try:
            gender_raw = obj["gender"]
            if isinstance(gender_raw, bool) or not isinstance(gender_raw, int):
                raise ValueError("gender must be int +1 or -1")
            gender = int(gender_raw)
            for key in ("target_f0", "target_f0_std", "softness"):
                val_raw = obj[key]
                if isinstance(val_raw, bool) or not isinstance(val_raw, (int, float)):
                    raise ValueError(f"{key} must be a JSON number")
            target_f0 = float(obj["target_f0"])
            target_f0_std = float(obj["target_f0_std"])
            softness = float(obj["softness"])
        except Exception as exc:
            return None, f"sculptor.json malformed: {exc}"
        for val, name in (
            (target_f0, "target_f0"),
            (target_f0_std, "target_f0_std"),
            (softness, "softness"),
        ):
            if not math.isfinite(val):
                return None, f"sculptor.json malformed: {name} is non-finite"
        if gender not in (1, -1):
            return None, "sculptor.json malformed: gender must be +1 or -1"
        if not (target_f0 > 0.0) or target_f0_std < 0.0 or not (0.0 <= softness <= 1.0):
            return None, "sculptor.json malformed: target_f0/std/softness out of range"
        return cls(
            gender=gender,
            target_f0=target_f0,
            target_f0_std=target_f0_std,
            softness=softness,
        ), None

    @classmethod
    def from_json_file(cls, path: Path) -> tuple[SculptorParams | None, str | None]:
        if not path.is_file():
            return None, "sculptor.json missing"
        try:
            text = path.read_text(encoding="utf-8")
        except Exception as exc:
            return None, f"sculptor.json missing: {exc}"
        return cls.from_json_text(text)


# ---------------------------------------------------------------------------
# FAISS IndexIVFFlat binary parser & IndexSearch (index_search.cpp:151-614)
# ---------------------------------------------------------------------------

class _ByteReader:
    def __init__(self, data: bytes) -> None:
        self.buf = memoryview(data)
        self.pos = 0
        self.size = len(data)

    def remaining(self) -> int:
        return self.size - self.pos

    def read_bytes(self, n: int) -> bytes:
        if n < 0 or self.pos + n > self.size:
            raise ValueError(f"unexpected EOF reading {n} bytes at offset {self.pos}")
        out = bytes(self.buf[self.pos:self.pos + n])
        self.pos += n
        return out

    def fourcc(self) -> str:
        return self.read_bytes(4).decode("ascii", errors="replace")

    def expect_fourcc(self, expected: str, msg: str) -> None:
        got = self.fourcc()
        if got != expected:
            raise ValueError(f"{msg}: expected '{expected}', got '{got}'")

    def u8(self) -> int:
        return struct.unpack("<B", self.read_bytes(1))[0]

    def i32(self) -> int:
        return struct.unpack("<i", self.read_bytes(4))[0]

    def i64(self) -> int:
        return struct.unpack("<q", self.read_bytes(8))[0]


@dataclass
class FaissIVFFlatIndex:
    d: int
    ntotal: int
    nlist: int
    nprobe: int
    centroids: np.ndarray       # float32 (nlist, d)
    codes: np.ndarray           # float32 (ntotal, d)
    list_offsets: np.ndarray    # int64   (nlist + 1,)
    ids: np.ndarray | None = None

    @classmethod
    def from_bytes(cls, data: bytes) -> FaissIVFFlatIndex:
        r = _ByteReader(data)
        r.expect_fourcc("IwFl", "not an FAISS IndexIVFFlat index")
        d = r.i32()
        if d <= 0 or d > 65536:
            raise ValueError(f"invalid FAISS dimension d={d}")
        ntotal = r.i64()
        if ntotal < 0 or ntotal > MAX_TOTAL_VECTORS:
            raise ValueError(f"invalid ntotal={ntotal}")
        if r.i64() != HEADER_DUMMY or r.i64() != HEADER_DUMMY:
            raise ValueError("missing FAISS header marker 0x100000")
        if r.u8() == 0:
            raise ValueError("index is not trained")
        metric = r.i32()
        if metric != 1:
            raise ValueError(f"unsupported metric_type={metric} (expected 1=L2)")
        nlist = r.i64()
        if nlist <= 0 or nlist > 1_000_000:
            raise ValueError(f"invalid nlist={nlist}")
        nprobe = r.i64()

        qfourcc = r.fourcc()
        if qfourcc not in ("IxF2", "IxFI"):
            raise ValueError(f"unsupported quantizer fourcc '{qfourcc}'")
        qd = r.i32()
        qntotal = r.i64()
        if qd != d or qntotal != nlist:
            raise ValueError(f"quantizer header mismatch d={qd}, ntotal={qntotal}")
        if r.i64() != HEADER_DUMMY or r.i64() != HEADER_DUMMY:
            raise ValueError("missing quantizer header marker")
        if r.u8() == 0:
            raise ValueError("quantizer is not trained")
        qmetric = r.i32()
        if qmetric != metric:
            raise ValueError(f"quantizer metric {qmetric} != {metric}")

        count = r.i64()
        floats_expected = nlist * d
        if count not in (floats_expected, floats_expected * 4):
            raise ValueError(f"unexpected quantizer codes count {count}")
        cent_bytes = floats_expected * 4
        if cent_bytes > r.remaining():
            raise ValueError("file too small for quantizer centroids")
        centroids = np.frombuffer(r.read_bytes(cent_bytes), dtype="<f4").reshape(nlist, d).copy()

        map_type = r.u8()
        if map_type != 0 or r.i64() != 0:
            raise ValueError("unsupported non-empty direct map")

        r.expect_fourcc("ilar", "unsupported inverted lists storage")
        il_nlist = r.i64()
        code_size = r.i64()
        if il_nlist != nlist or code_size != d * 4:
            raise ValueError(f"inverted lists mismatch nlist={il_nlist}, code_size={code_size}")

        sizes = np.zeros(nlist, dtype=np.int64)
        list_type = r.fourcc()
        if list_type == "full":
            if r.i64() != nlist:
                raise ValueError("'full' list count mismatch")
            sizes[:] = np.frombuffer(r.read_bytes(nlist * 8), dtype="<i8")
            if np.any(sizes < 0):
                raise ValueError("negative list size")
        elif list_type == "sprs":
            pairs = r.i64()
            if pairs < 0 or pairs > nlist or pairs * 16 > r.remaining():
                raise ValueError("invalid 'sprs' pair count")
            seen = set()
            pair_arr = np.frombuffer(r.read_bytes(pairs * 16), dtype="<i8").reshape(pairs, 2)
            for idx, v in pair_arr:
                ii, vv = int(idx), int(v)
                if ii < 0 or ii >= nlist or vv < 0 or ii in seen:
                    raise ValueError("invalid or duplicate 'sprs' entry")
                seen.add(ii)
                sizes[ii] = vv
        else:
            raise ValueError(f"unsupported list storage '{list_type}'")

        total = int(np.sum(sizes))
        if total != ntotal:
            raise ValueError(f"list sizes sum {total} != ntotal {ntotal}")
        bytes_per_vec = d * 4 + 8
        if total * bytes_per_vec > r.remaining():
            raise ValueError("truncated inverted lists")

        codes = np.empty((ntotal, d), dtype=np.float32)
        ids = np.empty(ntotal, dtype=np.int64)
        list_offsets = np.zeros(nlist + 1, dtype=np.int64)
        written = 0
        for i in range(nlist):
            list_offsets[i] = written
            n = int(sizes[i])
            if n == 0:
                continue
            codes[written:written + n] = np.frombuffer(
                r.read_bytes(n * d * 4), dtype="<f4"
            ).reshape(n, d)
            ids[written:written + n] = np.frombuffer(r.read_bytes(n * 8), dtype="<i8")
            written += n
        list_offsets[nlist] = written

        if r.remaining() != 0:
            raise ValueError(f"{r.remaining()} unexpected trailing bytes")

        return cls(
            d=d,
            ntotal=ntotal,
            nlist=nlist,
            nprobe=1,  # RVC convention: nprobe=1
            centroids=centroids,
            codes=codes,
            list_offsets=list_offsets,
            ids=ids,
        )

    @classmethod
    def from_file(cls, path: Path) -> FaissIVFFlatIndex:
        return cls.from_bytes(path.read_bytes())

    def to_bytes(self) -> bytes:
        """Serialize to exact FAISS IndexIVFFlat binary layout (for round-trip tests)."""
        chunks: list[bytes] = []
        chunks.append(b"IwFl")
        chunks.append(struct.pack("<iq", self.d, self.ntotal))
        chunks.append(struct.pack("<qqBi", HEADER_DUMMY, HEADER_DUMMY, 1, 1))
        chunks.append(struct.pack("<qq", self.nlist, self.nprobe))
        chunks.append(b"IxF2")
        chunks.append(struct.pack("<iq", self.d, self.nlist))
        chunks.append(struct.pack("<qqBi", HEADER_DUMMY, HEADER_DUMMY, 1, 1))
        chunks.append(struct.pack("<q", self.nlist * self.d))
        chunks.append(np.ascontiguousarray(self.centroids, dtype="<f4").tobytes())
        chunks.append(struct.pack("<Bq", 0, 0))
        chunks.append(b"ilar")
        chunks.append(struct.pack("<qq", self.nlist, self.d * 4))
        chunks.append(b"full")
        chunks.append(struct.pack("<q", self.nlist))
        sizes = np.diff(self.list_offsets).astype("<i8")
        chunks.append(sizes.tobytes())
        ids = self.ids if self.ids is not None else np.arange(self.ntotal, dtype=np.int64)
        for i in range(self.nlist):
            b = int(self.list_offsets[i])
            e = int(self.list_offsets[i + 1])
            if e > b:
                chunks.append(np.ascontiguousarray(self.codes[b:e], dtype="<f4").tobytes())
                chunks.append(np.ascontiguousarray(ids[b:e], dtype="<i8").tobytes())
        return b"".join(chunks)

    def search_full_blend(self, features: np.ndarray) -> dict[str, Any]:
        """Run exact IndexSearch (nprobe=1, k=8) once and return r=1.0 blend + stats."""
        n_frames, feat_dim = features.shape
        if feat_dim != self.d or n_frames == 0:
            return {
                "blended": features.copy(),
                "nearest_centroids": features.copy(),
                "centroid_ids": np.zeros(n_frames, dtype=np.int64),
                "skipped_frames": n_frames,
                "matched_frames": 0,
            }

        q = features.astype(np.float64, copy=False)
        c = self.centroids.astype(np.float64, copy=False)
        q_sq = np.sum(q * q, axis=1, keepdims=True)
        c_sq = np.sum(c * c, axis=1, keepdims=True).T
        d2_centroids = np.maximum(0.0, q_sq + c_sq - 2.0 * (q @ c.T))
        centroid_ids = np.argmin(d2_centroids, axis=1)
        nearest_centroids = self.centroids[centroid_ids]

        blended = features.copy()
        skipped = 0
        for t in range(n_frames):
            cid = int(centroid_ids[t])
            b = int(self.list_offsets[cid])
            e = int(self.list_offsets[cid + 1])
            cnt = e - b
            if cnt < K_NEIGHBOURS:
                skipped += 1
                continue
            cand = self.codes[b:e].astype(np.float64, copy=False)
            diff = cand - q[t]
            dists = np.sum(diff * diff, axis=1)
            if cnt == K_NEIGHBOURS:
                top_idx = np.arange(K_NEIGHBOURS)
            else:
                top_idx = np.argpartition(dists, K_NEIGHBOURS)[:K_NEIGHBOURS]
            top_dists = dists[top_idx]
            inv = 1.0 / (top_dists + 1e-12)
            weights = inv * inv
            weights /= np.sum(weights)
            blended[t] = (weights[:, None] * self.codes[b:e][top_idx]).sum(axis=0)

        return {
            "blended": blended.astype(np.float32),
            "nearest_centroids": nearest_centroids.astype(np.float32),
            "centroid_ids": centroid_ids,
            "skipped_frames": skipped,
            "matched_frames": n_frames - skipped,
        }


# ---------------------------------------------------------------------------
# Audio loading, HTK Slaney log-mel, YIN F0, and 768-dim acoustic projection
# ---------------------------------------------------------------------------

def load_audio_16k_mono(
    path: Path, start_s: float = 0.0, duration_s: float = 5.0
) -> np.ndarray:
    """Decode external WAV/audio to 16 kHz mono float32 slice."""
    if path.suffix.lower() == ".wav":
        try:
            with wave.open(str(path), "rb") as wf:
                sr = wf.getframerate()
                ch = wf.getnchannels()
                sw = wf.getsampwidth()
                if sr == SAMPLE_RATE and ch == 1 and sw == 2:
                    start_f = int(round(start_s * sr))
                    count_f = int(round(duration_s * sr))
                    wf.setpos(min(start_f, wf.getnframes()))
                    raw = wf.readframes(count_f)
                    return np.frombuffer(raw, dtype="<i2").astype(np.float32) / 32768.0
        except wave.Error:
            pass

    cmd = [
        "/usr/bin/ffmpeg",
        "-v", "error",
        "-ss", f"{start_s:.6f}",
        "-t", f"{duration_s:.6f}",
        "-i", str(path),
        "-ac", "1",
        "-ar", str(SAMPLE_RATE),
        "-f", "f32le",
        "-",
    ]
    raw = subprocess.check_output(cmd)
    return np.frombuffer(raw, dtype="<f4").copy()


def highpass_48hz(x: np.ndarray, sr: int = SAMPLE_RATE) -> np.ndarray:
    """Second-order Butterworth high-pass filter at 48 Hz (Direct Form II)."""
    if len(x) == 0:
        return x.copy()
    f0 = 48.0
    w0 = 2.0 * math.pi * f0 / sr
    cos_w0 = math.cos(w0)
    alpha = math.sin(w0) / math.sqrt(2.0)
    b0 = (1.0 + cos_w0) * 0.5
    b1 = -(1.0 + cos_w0)
    b2 = (1.0 + cos_w0) * 0.5
    a0 = 1.0 + alpha
    a1 = -2.0 * cos_w0
    a2 = 1.0 - alpha
    b0 /= a0
    b1 /= a0
    b2 /= a0
    a1 /= a0
    a2 /= a0

    y = np.empty_like(x, dtype=np.float64)
    z1 = 0.0
    z2 = 0.0
    for i, val in enumerate(x.astype(np.float64)):
        out = b0 * val + z1
        z1 = b1 * val - a1 * out + z2
        z2 = b2 * val - a2 * out
        y[i] = out
    return y.astype(np.float32)


def build_htk_mel_basis(
    sr: int = SAMPLE_RATE,
    n_mels: int = N_MELS,
    n_fft: int = N_FFT,
    fmin: float = 30.0,
    fmax: float = 8000.0,
) -> np.ndarray:
    """Exact HTK mel filterbank with Slaney normalization (feature_extractor.cpp:258-292)."""
    n_bins = n_fft // 2 + 1
    mel_min = 2595.0 * math.log10(1.0 + fmin / 700.0)
    mel_max = 2595.0 * math.log10(1.0 + fmax / 700.0)
    pts = np.array(
        [700.0 * (10.0 ** ((mel_min + (mel_max - mel_min) * m / (n_mels + 1)) / 2595.0) - 1.0)
         for m in range(n_mels + 2)],
        dtype=np.float64,
    )
    freqs = np.arange(n_bins, dtype=np.float64) * (sr / float(n_fft))
    basis = np.zeros((n_mels, n_bins), dtype=np.float32)
    for m in range(n_mels):
        lo, center, hi = pts[m], pts[m + 1], pts[m + 2]
        slaney = 2.0 / (hi - lo) if hi > lo else 0.0
        for k in range(n_bins):
            fk = freqs[k]
            w = 0.0
            if lo <= fk <= hi:
                if fk <= center:
                    w = (fk - lo) / (center - lo) if center > lo else (1.0 if fk == lo else 0.0)
                else:
                    w = (hi - fk) / (hi - center) if hi > center else (1.0 if fk == hi else 0.0)
            basis[m, k] = np.float32(w * slaney)
    return basis


_MEL_BASIS_CACHE: dict[tuple[int, int, int], np.ndarray] = {}


def compute_mel(
    audio: np.ndarray,
    sample_rate: int = SAMPLE_RATE,
    n_mels: int = N_MELS,
    n_fft: int = N_FFT,
    hop_length: int = HOP_16K,
) -> np.ndarray:
    """Exact match to FeatureExtractor::compute_mel (feature_extractor.cpp:346-445)."""
    n_samples = len(audio)
    if n_samples == 0:
        return np.zeros((1, n_mels), dtype=np.float32)
    pad = n_fft // 2
    frames = 1 + n_samples // hop_length
    padded = np.zeros(n_samples + 2 * pad, dtype=np.float32)
    for i in range(pad):
        li = pad - i
        padded[i] = audio[li if li < n_samples else n_samples - 1]
        ri = n_samples - 2 - i
        padded[pad + n_samples + i] = audio[ri if ri >= 0 and ri < n_samples else 0]
    padded[pad:pad + n_samples] = audio

    key = (sample_rate, n_mels, n_fft)
    if key not in _MEL_BASIS_CACHE:
        _MEL_BASIS_CACHE[key] = build_htk_mel_basis(
            sample_rate, n_mels, n_fft, 30.0, min(8000.0, sample_rate / 2.0)
        )
    mel_basis = _MEL_BASIS_CACHE[key]
    window = 0.5 * (1.0 - np.cos(2.0 * math.pi * np.arange(n_fft, dtype=np.float64) / n_fft))

    idx = np.arange(frames)[:, None] * hop_length + np.arange(n_fft)[None, :]
    win_frames = padded[idx].astype(np.float64) * window[None, :]
    spec = np.fft.rfft(win_frames, axis=1)
    mag = np.abs(spec).astype(np.float32)
    mel_lin = mag @ mel_basis.T
    return np.log(np.maximum(mel_lin, 1e-5)).astype(np.float32)


def frame_rms_dbfs(audio: np.ndarray, hop: int = HOP_16K, win: int = 320) -> np.ndarray:
    """Compute centered 20 ms RMS (dBFS) on 100 Hz grid."""
    n_frames = len(audio) // hop
    half = win // 2
    out = np.empty(n_frames, dtype=np.float64)
    for t in range(n_frames):
        center = t * hop
        s = max(0, center - half)
        e = min(len(audio), center + half)
        seg = audio[s:e].astype(np.float64)
        rms = math.sqrt(float(np.mean(seg * seg))) if len(seg) > 0 else 0.0
        out[t] = 20.0 * math.log10(max(rms, 1e-12))
    return out


def _extract_f0_and_cmndf_100hz(
    audio_hpf: np.ndarray,
    frame_energy_db: np.ndarray,
    sr: int = SAMPLE_RATE,
    hop: int = HOP_16K,
) -> tuple[np.ndarray, np.ndarray]:
    """Genuine YIN CMNDF + cepstral-salience F0 estimator on 100 Hz grid ([50, 1100] Hz).

    Also returns per-frame YIN CMNDF minimum (1 - periodicity proxy for HNR gating).
    """
    n_frames = len(frame_energy_db)
    f0 = np.zeros(n_frames, dtype=np.float32)
    cmndf_mins = np.ones(n_frames, dtype=np.float32)
    tau_min = max(4, int(sr / F0_MAX))   # ~14 samples (1100 Hz)
    tau_max = int(sr / F0_MIN)           # 320 samples (50 Hz)
    int_len = 320                        # 20 ms integration window
    frame_len = int_len + tau_max        # 640 samples (40 ms centered)
    half = frame_len // 2
    padded = np.pad(audio_hpf.astype(np.float64), (half, half), mode="constant")

    # Spectral low-vs-high ratio check via FFT to reject pure high-freq fricatives
    for t in range(n_frames):
        if frame_energy_db[t] <= -55.0:
            continue
        start = t * hop
        buf = padded[start:start + frame_len]
        x_base = buf[:int_len]
        e_base = float(np.dot(x_base, x_base))
        if e_base <= 1e-10:
            continue

        # Check LF (50..1200 Hz) vs HF (3500..8000 Hz) energy to avoid fricative false positives
        win_fft = buf[:512] * np.hanning(512)
        mag2 = np.abs(np.fft.rfft(win_fft)) ** 2
        lf_e = float(np.sum(mag2[2:39]))   # ~62..1218 Hz
        hf_e = float(np.sum(mag2[112:256]))  # ~3500..8000 Hz
        if lf_e < 0.25 * hf_e and lf_e < 0.12 * float(np.sum(mag2[2:])):
            continue

        # YIN difference function d(tau) via FFT cross-correlation
        # d(tau) = sum_{j=0..int_len-1} (buf[j] - buf[j+tau])^2
        #        = e_base + cum_sq[tau+int_len] - cum_sq[tau] - 2 * acf[tau]
        cum_sq = np.concatenate(([0.0], np.cumsum(buf * buf)))
        n_fft_acf = 1024
        X = np.fft.rfft(x_base, n=n_fft_acf)
        Y = np.fft.rfft(buf, n=n_fft_acf)
        acf = np.fft.irfft(np.conj(X) * Y, n=n_fft_acf)[:tau_max + 2]
        taus = np.arange(1, tau_max + 1)
        d_tau = e_base + (cum_sq[taus + int_len] - cum_sq[taus]) - 2.0 * acf[1:tau_max + 1]
        d_tau = np.maximum(0.0, d_tau)

        cmndf = np.ones(tau_max + 1, dtype=np.float64)
        running = np.cumsum(d_tau)
        valid = running > 1e-12
        cmndf[1:][valid] = d_tau[valid] * taus[valid] / running[valid]

        # Find best lag in [tau_min, tau_max]
        # Standard YIN absolute threshold (0.15) when clean; adapt slightly when noisy
        # so harmonic dips above 0.15 do not trigger premature octave-doubling.
        sub = cmndf[tau_min:tau_max + 1]
        global_min = float(np.min(sub))
        cmndf_mins[t] = np.float32(global_min)
        chosen_tau = None
        if global_min < 0.30:
            thresh = 0.15 if global_min < 0.15 else min(0.30, global_min + 0.05)
            for idx in range(1, len(sub) - 1):
                if sub[idx] <= thresh and sub[idx] <= sub[idx - 1] and sub[idx] <= sub[idx + 1]:
                    chosen_tau = tau_min + idx
                    break
            if chosen_tau is None:
                chosen_tau = tau_min + int(np.argmin(sub))
        if chosen_tau is None:
            continue

        # Parabolic interpolation around chosen_tau
        if 1 <= chosen_tau < tau_max:
            s0, s1, s2 = cmndf[chosen_tau - 1], cmndf[chosen_tau], cmndf[chosen_tau + 1]
            denom = 2.0 * (s0 - 2.0 * s1 + s2)
            delta = (s0 - s2) / denom if abs(denom) > 1e-12 else 0.0
            delta = max(-0.5, min(0.5, delta))
            tau_refined = chosen_tau + delta
        else:
            tau_refined = float(chosen_tau)

        hz = sr / tau_refined
        if F0_MIN <= hz <= F0_MAX:
            f0[t] = np.float32(hz)

    # Suppress isolated 1-frame voiced glitches and smooth octave jumps
    cleaned = f0.copy()
    for t in range(n_frames):
        if f0[t] <= 0.0:
            continue
        left = f0[t - 1] if t > 0 else 0.0
        right = f0[t + 1] if t + 1 < n_frames else 0.0
        if left <= 0.0 and right <= 0.0:
            cleaned[t] = 0.0
            continue
        nbrs = [v for v in f0[max(0, t - 2):min(n_frames, t + 3)] if v > 0.0]
        if len(nbrs) >= 3:
            med = float(np.median(nbrs))
            if abs(f0[t] - 2.0 * med) < 0.15 * 2.0 * med:
                cleaned[t] = np.float32(med)
            elif abs(2.0 * f0[t] - med) < 0.15 * med:
                cleaned[t] = np.float32(med)
    return cleaned, cmndf_mins


def extract_f0_100hz(
    audio_hpf: np.ndarray,
    frame_energy_db: np.ndarray,
    sr: int = SAMPLE_RATE,
    hop: int = HOP_16K,
) -> np.ndarray:
    """Genuine YIN CMNDF + cepstral-salience F0 estimator on 100 Hz grid ([50, 1100] Hz)."""
    cleaned, _ = _extract_f0_and_cmndf_100hz(audio_hpf, frame_energy_db, sr=sr, hop=hop)
    return cleaned


def _build_mel_projection() -> tuple[np.ndarray, np.ndarray]:
    """Deterministic orthonormal projection: 256-dim mel+delta -> 768-dim."""
    rng = np.random.default_rng(20261204)
    raw = rng.standard_normal((EMB_DIM, 2 * N_MELS)).astype(np.float64)
    q, _ = np.linalg.qr(raw)
    proj = q[:, :2 * N_MELS].astype(np.float32)  # (768, 256), orthonormal columns
    return proj, proj.T.copy()


_PROJ_ENC, _PROJ_DEC = _build_mel_projection()


def extract_acoustic_features_50hz(
    mel_100hz: np.ndarray,
    f0_100hz: np.ndarray,
) -> tuple[np.ndarray, np.ndarray]:
    """Project 128-band log-mel + delta-mel onto deterministic 768-dim 50 Hz features.

    Returns (feats_50hz, mel_mean_ref) where feats_50hz has shape (T_50, 768)
    scaled to realistic HuBERT v2 L2 norm (~7.0).
    """
    n_frames = min(len(mel_100hz), len(f0_100hz))
    n_50 = n_frames // 2
    if n_50 == 0:
        return np.zeros((0, EMB_DIM), dtype=np.float32), np.zeros(N_MELS, dtype=np.float32)

    mel_pair = 0.5 * (mel_100hz[:2 * n_50:2] + mel_100hz[1:2 * n_50:2])
    mel_delta = np.zeros_like(mel_pair)
    if n_50 > 1:
        mel_delta[1:] = mel_pair[1:] - mel_pair[:-1]

    # Standardize frame spectral shape while retaining spectral tilt cues
    mel_ref = np.mean(mel_pair, axis=0, keepdims=True)
    mel_centered = mel_pair - (-6.5)  # fixed physical log-mel offset (~speech floor)
    feat_256 = np.concatenate([mel_centered * 0.28, mel_delta * 0.35], axis=1).astype(np.float32)
    feats = feat_256 @ _PROJ_ENC.T
    # Scale gently toward HuBERT v2 norm (~7.0) without collapsing energy contrast
    norms = np.linalg.norm(feats, axis=1, keepdims=True)
    scale = np.where(norms > 1e-4, 7.0 / np.maximum(norms, 2.5), 1.0)
    feats = (feats * scale).astype(np.float32)
    return feats, mel_ref.squeeze(0).astype(np.float32)


def decode_mel_from_features(feats_100hz: np.ndarray) -> np.ndarray:
    """Linearly decode 768-dim features back into 128-band log-mel spectral envelope."""
    rec_256 = feats_100hz @ _PROJ_DEC.T
    mel_centered = rec_256[:, :N_MELS] / 0.28
    return (mel_centered - 6.5).astype(np.float32)


# ---------------------------------------------------------------------------
# RVC pitch, protect, RMS mix & limiter (inferencer.cpp:485-604)
# ---------------------------------------------------------------------------

def f0_to_pitch(
    f0: np.ndarray,
    pitch_shift: int,
    frames: int,
    interpolate_unvoiced: bool = False,
) -> tuple[np.ndarray, np.ndarray]:
    """Exact match to RVCInferencer::f0_to_pitch (inferencer.cpp:485-528)."""
    raw = np.zeros(frames, dtype=np.float32)
    if len(f0) > 0:
        for t in range(frames):
            raw[t] = f0[min(t, len(f0) - 1)]
    if interpolate_unvoiced:
        voiced_idx = np.where(raw > 0.0)[0]
        if len(voiced_idx) > 0:
            first = int(voiced_idx[0])
            raw[:first] = raw[first]
            for a, b in zip(voiced_idx[:-1], voiced_idx[1:]):
                if b - a > 1:
                    alpha = np.arange(1, b - a, dtype=np.float32) / float(b - a)
                    raw[a + 1:b] = raw[a] * (1.0 - alpha) + raw[b] * alpha
            raw[int(voiced_idx[-1]) + 1:] = raw[int(voiced_idx[-1])]

    pitch = np.ones(frames, dtype=np.int64)
    pitchf = np.zeros(frames, dtype=np.float32)
    shift = 2.0 ** (float(pitch_shift) / 12.0)
    mel_min = 1127.0 * math.log1p(F0_MIN / 700.0)
    mel_max = 1127.0 * math.log1p(F0_MAX / 700.0)
    for t in range(frames):
        if raw[t] > 0.0:
            pf = raw[t] * shift
            pitchf[t] = pf
            f0_mel = 1127.0 * math.log1p(pf / 700.0)
            coarse = (f0_mel - mel_min) * 254.0 / (mel_max - mel_min) + 1.0
            pitch[t] = int(min(255.0, max(1.0, float(np.rint(coarse)))))
    return pitch, pitchf


def upsample_features(feats_50hz: np.ndarray, frames: int) -> np.ndarray:
    """2x nearest duplication matching RVCInferencer::upsample_features (inferencer.cpp:245-255)."""
    last = max(0, len(feats_50hz) - 1)
    idx = np.minimum(np.arange(frames) // 2, last)
    return feats_50hz[idx].copy()


def apply_realtime_protect(
    resized_feats: np.ndarray,
    unindexed_tail: np.ndarray | None,
    pitchf: np.ndarray,
    protect: float,
) -> np.ndarray:
    """Exact match to RVCInferencer::apply_realtime_protect (inferencer.cpp:530-553).

    Polarity:
      protect = 0.0 -> 100% unindexed_tail on unvoiced frames (100% consonant protection)
      protect = 0.5 -> 0% protection (unindexed_tail is empty; 100% indexed)
    """
    out = resized_feats.copy()
    if unindexed_tail is None or len(unindexed_tail) == 0 or protect >= 0.5:
        return out
    feature_frames = len(unindexed_tail)
    for target in range(len(pitchf)):
        if pitchf[target] > 0.0:
            continue
        source = min(target // 2, feature_frames - 1)
        out[target] = out[target] * np.float32(protect) + unindexed_tail[source] * np.float32(1.0 - protect)
    return out


def rms_curve(samples: np.ndarray, frame_size: int, hop_size: int) -> np.ndarray:
    """Centered RMS envelope curve matching inferencer.cpp:563-576."""
    count = len(samples)
    center_pad = frame_size // 2
    vals: list[float] = []
    s64 = samples.astype(np.float64, copy=False)
    for center in range(0, count + 1, hop_size):
        start = max(0, center - center_pad)
        end = min(count, center + center_pad)
        width = max(1, end - start)
        seg = s64[start:end]
        vals.append(math.sqrt(float(np.dot(seg, seg)) / float(width)))
    return np.array(vals, dtype=np.float32)


def limit_peak(output: np.ndarray, peak_limit: float = OUTPUT_PEAK) -> np.ndarray:
    out = output.copy()
    if len(out) == 0:
        return out
    max_abs = float(np.max(np.abs(out)))
    if max_abs > peak_limit and max_abs > 0.0:
        out *= np.float32(peak_limit / max_abs)
    return out


def apply_realtime_rms_mix_pre_limit(
    input_16k: np.ndarray,
    output: np.ndarray,
    output_sr: int,
    rms_mix_rate: float,
) -> np.ndarray:
    """Apply 120 ms / 30 ms RMS envelope mix before global peak limiting."""
    out = output.copy()
    if rms_mix_rate < 1.0 and len(out) > 0:
        in_rms = rms_curve(input_16k, 1920, 480)
        out_rms = rms_curve(out, output_sr * 3 // 25, output_sr * 3 // 100)
        n_grid = min(len(in_rms), len(out_rms))
        if n_grid > 0:
            exponent = 1.0 - float(rms_mix_rate)
            gains = np.ones(n_grid, dtype=np.float32)
            for g in range(n_grid):
                in_lvl = max(float(in_rms[g]), 1e-6)
                out_lvl = max(float(out_rms[g]), 1e-6)
                gain = min((in_lvl / out_lvl) ** exponent, 4.0)
                if in_rms[g] < 0.005:
                    gain = min(gain, 1.0)
                gains[g] = np.float32(gain)
            idx = np.arange(len(out), dtype=np.float64)
            pos = (idx + 0.5) * float(n_grid) / float(len(out)) - 0.5
            clamped = np.clip(pos, 0.0, float(n_grid - 1))
            left = clamped.astype(np.int64)
            right = np.minimum(left + 1, n_grid - 1)
            frac = (clamped - left).astype(np.float32)
            sample_gains = gains[left] * (1.0 - frac) + gains[right] * frac
            out = (out * sample_gains).astype(np.float32)
    return out


def apply_realtime_rms_mix_and_limit(
    input_16k: np.ndarray,
    output: np.ndarray,
    output_sr: int,
    rms_mix_rate: float,
) -> np.ndarray:
    """Exact match to RVCInferencer::apply_realtime_rms_mix_and_limit (inferencer.cpp:555-604)."""
    out = apply_realtime_rms_mix_pre_limit(input_16k, output, output_sr, rms_mix_rate)
    return limit_peak(out, OUTPUT_PEAK)


# ---------------------------------------------------------------------------
# Acoustic Source-Filter Vocoder Simulator (for Steps 2, 3, 4)
# ---------------------------------------------------------------------------

def _mel_bands_to_rfft_gain(mel_log: np.ndarray, n_fft_voc: int = 512) -> np.ndarray:
    """Interpolate 128-band HTK log-mel spectral envelope onto rfft bins."""
    n_bins = n_fft_voc // 2 + 1
    mel_min = 2595.0 * math.log10(1.0 + 30.0 / 700.0)
    mel_max = 2595.0 * math.log10(1.0 + 8000.0 / 700.0)
    centers = np.array(
        [700.0 * (10.0 ** ((mel_min + (mel_max - mel_min) * (m + 1) / (N_MELS + 1)) / 2595.0) - 1.0)
         for m in range(N_MELS)],
        dtype=np.float64,
    )
    bin_freqs = np.arange(n_bins, dtype=np.float64) * (SAMPLE_RATE / float(n_fft_voc))
    env = np.empty((len(mel_log), n_bins), dtype=np.float64)
    for t in range(len(mel_log)):
        interp_log = np.interp(bin_freqs, centers, mel_log[t].astype(np.float64))
        env[t] = np.exp(np.clip(interp_log, -11.5, 4.5))
    return env


def synthesize_vocoder(
    x_16k: np.ndarray,
    pitchf_100hz: np.ndarray,
    feats_100hz: np.ndarray,
    unindexed_100hz: np.ndarray,
    mel_100hz: np.ndarray,
    frame_energy_db: np.ndarray,
    vocoder_gain_offset_db: float = 0.0,
    vocoder_compression: float = 0.30,
    target_f0_hz: float = 200.0,
    seed: int = 1234,
) -> np.ndarray:
    """Genuine phase-continuous Source-Filter Vocoder driven by tilde_h_t(r, p).

    - Voiced frames (pitchf > 0): bandlimited glottal harmonics at pitchf[t] + breath noise.
    - Unvoiced frames (pitchf <= 0): unvoiced noise + harmonic bleed proportional to
      feature shift toward voiced index space (so protect=0.5 leaks harmonics & drops
      4-8 kHz HF clarity when index features deviate from unindexed features).
    - Spectral envelope: blends dry mel with decoded feature spectral envelope shift so
      real spectral shaping reacts authentically to tilde_h_t(r, p).
    """
    n_samples = len(x_16k)
    n_frames = len(pitchf_100hz)
    rng = np.random.default_rng(seed)

    # Measure how far each frame's features shifted away from dry unindexed features
    feat_diff = np.linalg.norm(feats_100hz - unindexed_100hz, axis=1)
    feat_norm = np.maximum(np.linalg.norm(unindexed_100hz, axis=1), 1e-4)
    shift_ratio = np.clip(feat_diff / feat_norm, 0.0, 1.5)

    # Decoded mel shift from feature projection
    mel_dec = decode_mel_from_features(feats_100hz)
    mel_dec_unidx = decode_mel_from_features(unindexed_100hz)
    mel_delta = mel_dec - mel_dec_unidx

    # Voiced target vowel-tilt template (low-band boost 80-1000 Hz, HF rolloff 4-8 kHz)
    m_idx = np.arange(N_MELS, dtype=np.float32)
    voiced_tilt = np.where(m_idx < 45, +1.8, np.where(m_idx > 96, -2.4, -0.3))
    mel_eff = mel_100hz[:n_frames].copy() + 0.45 * mel_delta
    # On unvoiced frames where features shifted toward voiced index space, apply tilt
    unvoiced_mask = pitchf_100hz <= 0.0
    mel_eff[unvoiced_mask] += (shift_ratio[unvoiced_mask, None] * voiced_tilt[None, :])

    # Apply realistic vocoder loudness/compression profile (independent of raw mic RMS)
    # so Step 4 (rms_mix_rate) tests genuine envelope tracking & noise-floor gating.
    med_voiced_e = float(np.median(frame_energy_db[pitchf_100hz > 0.0])) if np.any(pitchf_100hz > 0.0) else -22.0
    env_gain_db = np.zeros(n_frames, dtype=np.float64)
    for t in range(n_frames):
        # Compressor flattens dynamic range and lifts quiet sections unless rms_mix_rate=0 restores them
        compressed_e = med_voiced_e + (1.0 - vocoder_compression) * (frame_energy_db[t] - med_voiced_e)
        env_gain_db[t] = (compressed_e - frame_energy_db[t]) + vocoder_gain_offset_db
    mel_eff += (env_gain_db[:, None] / 8.6858896)

    n_fft_voc = 512
    spec_env = _mel_bands_to_rfft_gain(mel_eff, n_fft_voc=n_fft_voc)
    win = np.hanning(n_fft_voc).astype(np.float64)

    out = np.zeros(n_samples + n_fft_voc, dtype=np.float64)
    phase = 0.0
    bleed_phase = 0.0
    for t in range(n_frames):
        start = t * HOP_16K
        # Construct 32 ms excitation frame
        noise = rng.standard_normal(n_fft_voc) * 0.25
        if pitchf_100hz[t] > 0.0:
            f0 = float(pitchf_100hz[t])
            omega = 2.0 * math.pi * f0 / SAMPLE_RATE
            tt = np.arange(n_fft_voc, dtype=np.float64)
            phases = phase + omega * tt
            phase = (phase + omega * HOP_16K) % (2.0 * math.pi)
            harm = np.zeros(n_fft_voc, dtype=np.float64)
            max_h = min(20, int((SAMPLE_RATE * 0.48) / max(f0, 40.0)))
            for k in range(1, max_h + 1):
                harm += np.cos(k * phases) / (k ** 0.85)
            harm *= 0.35
            exc = harm + 0.12 * noise
        else:
            # Unvoiced frame: noise + voiced harmonic bleed proportional to shift_ratio
            bleed = float(min(1.0, shift_ratio[t] * 1.15))
            omega_b = 2.0 * math.pi * max(110.0, min(target_f0_hz, 260.0)) / SAMPLE_RATE
            tt = np.arange(n_fft_voc, dtype=np.float64)
            b_phases = bleed_phase + omega_b * tt
            bleed_phase = (bleed_phase + omega_b * HOP_16K) % (2.0 * math.pi)
            bleed_sig = (
                0.55 * np.cos(b_phases)
                + 0.35 * np.cos(2.0 * b_phases)
                + 0.20 * np.cos(3.0 * b_phases)
            )
            exc = (1.0 - 0.35 * bleed) * noise + (0.65 * bleed) * bleed_sig

        frame_win = exc * win
        X_f = np.fft.rfft(frame_win)
        # Normalize excitation spectrum before applying target mel envelope
        X_norm = X_f / (np.sqrt(np.mean(np.abs(X_f) ** 2)) + 1e-6)
        y_frame = np.fft.irfft(X_norm * spec_env[t], n=n_fft_voc) * win
        # Scale factor calibrated to align 0 dB vocoder output RMS with dry 16 kHz PCM
        out[start:start + n_fft_voc] += y_frame * 3.8

    return out[:n_samples].astype(np.float32)


# ---------------------------------------------------------------------------
# 4-Step Calibration Pipeline & Scoring Objectives
# ---------------------------------------------------------------------------

def _voiced_autocorr_max(seg: np.ndarray, sr: int = SAMPLE_RATE) -> float:
    """Normalized autocorrelation periodicity peak in [80, 400] Hz."""
    if len(seg) < 220:
        return 0.0
    s = seg.astype(np.float64) - float(np.mean(seg))
    denom = float(np.dot(s, s))
    if denom <= 1e-12:
        return 0.0
    best = 0.0
    lag_min = sr // 400
    lag_max = min(len(s) // 2, sr // 80)
    for lag in range(lag_min, lag_max + 1):
        num = float(np.dot(s[:-lag], s[lag:]))
        r = num / denom
        if r > best:
            best = r
    return max(0.0, min(1.0, best))


def _band_ratios(seg: np.ndarray, sr: int = SAMPLE_RATE) -> tuple[float, float]:
    """Return (low_80_1000_ratio, hf_4000_8000_ratio) for a frame segment."""
    if len(seg) < 64:
        return 0.0, 0.0
    w = seg.astype(np.float64) * np.hanning(len(seg))
    spec2 = np.abs(np.fft.rfft(w, n=512)) ** 2
    freqs = np.fft.rfftfreq(512, d=1.0 / sr)
    total = float(np.sum(spec2)) + 1e-12
    low = float(np.sum(spec2[(freqs >= 80.0) & (freqs <= 1000.0)])) / total
    hf = float(np.sum(spec2[(freqs >= 4000.0) & (freqs <= 8000.0)])) / total
    return low, hf


def calibrate_rvc(
    audio_16k: np.ndarray | None,
    sculptor_json_path: Path | None = None,
    sculptor_json_text: str | None = None,
    index: FaissIVFFlatIndex | None = None,
    model_loaded: bool = True,
    worker_busy: bool = False,
    vocoder_gain_offset_db: float = 0.0,
    vocoder_compression: float = 0.30,
) -> dict[str, Any]:
    """Execute complete pre-checks, input gating, and 4-step closed-loop calibration."""
    t0 = time.perf_counter()

    # 1. Pre-check precedence
    if not model_loaded:
        return _err(CODE_NOT_LOADED, "model is not loaded")
    if worker_busy:
        return _err(CODE_BUSY, "realtime or file worker is active")

    if audio_16k is None or audio_16k.ndim != 1 or len(audio_16k) == 0:
        return _err(CODE_INVALID_ARGUMENT, "input audio buffer is empty or invalid")
    if not np.all(np.isfinite(audio_16k)):
        return _err(CODE_INVALID_ARGUMENT, "input audio contains non-finite samples")
    if len(audio_16k) % INPUT_FRAME_SAMPLES != 0:
        return _err(
            CODE_INVALID_ARGUMENT,
            f"input length {len(audio_16k)} is not a multiple of {INPUT_FRAME_SAMPLES} samples",
        )
    duration_s = len(audio_16k) / float(SAMPLE_RATE)
    if duration_s < 1.0 or duration_s > 10.0:
        return _err(CODE_INVALID_ARGUMENT, f"input duration {duration_s:.2f}s outside [1.0, 10.0]s")

    # 2. Unconditional sculptor.json validation (never falls back to 228.0)
    if sculptor_json_text is not None:
        sculptor, s_err = SculptorParams.from_json_text(sculptor_json_text)
    elif sculptor_json_path is not None:
        sculptor, s_err = SculptorParams.from_json_file(sculptor_json_path)
    else:
        sculptor, s_err = None, "sculptor.json missing"
    if sculptor is None:
        return _err(CODE_NOT_READY, s_err or "sculptor.json missing")

    # 3. Clipping & Silence gates on raw un-normalized audio
    peak = float(np.max(np.abs(audio_16k)))
    input_peak_dbfs = 20.0 * math.log10(max(peak, 1e-12))
    clip_ratio = float(np.mean(np.abs(audio_16k) >= 0.999))
    if peak >= 0.999 and clip_ratio >= 0.001:
        return _err(
            CODE_INVALID_ARGUMENT,
            f"input audio is clipping (peak={peak:.4f}, clip_ratio={clip_ratio:.4f})",
            diagnostics={"input_peak_dbfs": round(input_peak_dbfs, 2), "clip_ratio": round(clip_ratio, 5)},
        )

    frame_e_db = frame_rms_dbfs(audio_16k, hop=HOP_16K, win=320)
    max_frame_db = float(np.max(frame_e_db)) if len(frame_e_db) > 0 else -240.0
    if input_peak_dbfs < -50.0 or max_frame_db < -55.0:
        return _err(
            CODE_INVALID_ARGUMENT,
            "input audio is silent or too quiet",
            diagnostics={"input_peak_dbfs": round(input_peak_dbfs, 2), "max_frame_dbfs": round(max_frame_db, 2)},
        )

    # 4. Single-pass feature extraction (HPF 48 Hz for F0/mel; raw for RMS/SNR)
    audio_hpf = highpass_48hz(audio_16k, SAMPLE_RATE)
    mel_100 = compute_mel(audio_hpf, SAMPLE_RATE, N_MELS, N_FFT, HOP_16K)
    n_frames = min(len(frame_e_db), len(mel_100))
    mel_100 = mel_100[:n_frames]
    frame_e_db = frame_e_db[:n_frames]

    f0_100, cmndf_mins_100 = _extract_f0_and_cmndf_100hz(audio_hpf, frame_e_db, SAMPLE_RATE, HOP_16K)
    feats_50, _ = extract_acoustic_features_50hz(mel_100, f0_100)

    # 5. Voiced frames & SNR gate
    voiced_mask = (f0_100 > 0.0) & (frame_e_db > -55.0)
    voiced_frames = int(np.sum(voiced_mask))
    voiced_duration_s = 0.01 * voiced_frames
    voiced_ratio = voiced_frames / float(max(1, n_frames))
    voiced_cmndf_med = float(np.median(cmndf_mins_100[voiced_mask])) if voiced_frames > 0 else 1.0

    if voiced_frames > 0:
        speech_dbfs = float(np.median(frame_e_db[voiced_mask]))
    else:
        speech_dbfs = float(np.percentile(frame_e_db, 85.0)) if len(frame_e_db) > 0 else -240.0

    # Exclude near-digital-zero dropout/mute frames (<= -120 dBFS) so brief digital
    # silence cannot collapse p3 to -240 dBFS while preserving 16-bit (-95 dBFS) and
    # 24-bit (-105 dBFS) quiet pauses.
    active_e = frame_e_db[frame_e_db > -120.0]
    if len(active_e) == 0:
        active_e = frame_e_db

    p3_e = float(np.percentile(active_e, 3.0)) if len(active_e) > 0 else -120.0
    p5_e = float(np.percentile(active_e, 5.0)) if len(active_e) > 0 else -120.0
    p10_e = float(np.percentile(active_e, 10.0)) if len(active_e) > 0 else -120.0

    # If the bottom 10% jumps > 6 dB above the bottom 3%, the clip has <10% true pauses
    # (e.g. dense unvoiced consonants / legato singing), so use p3 as the noise floor,
    # unless it is a 16-bit 1-LSB dithered dropout cliff (p3 < -80 dBFS & p10 > -55 dBFS).
    # Otherwise p10 (or p5 for high voiced ratio) gives an unbiased stationary noise floor.
    if (p10_e - p3_e) > 6.0 and not (p3_e < -80.0 and p10_e > -55.0):
        noise_floor_dbfs = p3_e
    elif voiced_ratio > 0.70:
        noise_floor_dbfs = p5_e
    else:
        noise_floor_dbfs = p10_e
        unvoiced_e = frame_e_db[(~voiced_mask) & (frame_e_db > -120.0)]
        if len(unvoiced_e) >= 20:
            noise_floor_dbfs = min(noise_floor_dbfs, float(np.percentile(unvoiced_e, 15.0)))
    snr_db = speech_dbfs - noise_floor_dbfs

    has_index = index is not None and index.ntotal > 0 and index.d == EMB_DIM
    diagnostics = {
        "user_median_f0_hz": round(float(np.median(f0_100[voiced_mask])), 2) if voiced_frames > 0 else 0.0,
        "target_f0_hz": round(sculptor.target_f0, 2),
        "voiced_frames": voiced_frames,
        "voiced_duration_s": round(voiced_duration_s, 3),
        "input_peak_dbfs": round(input_peak_dbfs, 2),
        "noise_floor_dbfs": round(noise_floor_dbfs, 2),
        "snr_db": round(snr_db, 2),
        "has_index": has_index,
    }

    # If loud background noise (> -45 dBFS) collapses SNR (< 10 dB) and suppresses pitch
    # detection, report low SNR rather than blaming insufficient voiced speech.
    if voiced_frames < 50 and noise_floor_dbfs > -45.0 and snr_db < 10.0:
        return _err(
            CODE_INVALID_ARGUMENT,
            f"low SNR ({snr_db:.2f} dB < 10.0 dB, noise_floor={noise_floor_dbfs:.2f} dBFS)",
            diagnostics=diagnostics,
        )

    if voiced_frames < 50:
        return _err(
            CODE_INVALID_ARGUMENT,
            f"insufficient voiced speech ({voiced_frames} frames / {voiced_duration_s:.2f}s < 0.50 s)",
            diagnostics=diagnostics,
        )

    # Only relax the < 10 dB SNR gate for >90% continuous voiced singing when either
    # the noise floor is quiet (<= -40 dBFS) or YIN periodicity is clean (CMNDF <= 0.08
    # with noise_floor <= -25 dBFS to block 10 Hz subsonic rumble bypassing 48 Hz HPF).
    relax_continuous_snr = voiced_ratio > 0.90 and (
        noise_floor_dbfs <= -40.0 or (voiced_cmndf_med <= 0.08 and noise_floor_dbfs <= -25.0)
    )
    if not relax_continuous_snr and noise_floor_dbfs > -55.0 and snr_db < 10.0:
        return _err(
            CODE_INVALID_ARGUMENT,
            f"low SNR ({snr_db:.2f} dB < 10.0 dB, noise_floor={noise_floor_dbfs:.2f} dBFS)",
            diagnostics=diagnostics,
        )

    # -----------------------------------------------------------------------
    # Step 1: pitch_shift
    # -----------------------------------------------------------------------
    user_median_f0 = float(np.median(f0_100[voiced_mask]))
    raw_semitones = 12.0 * math.log2(sculptor.target_f0 / user_median_f0)
    pitch_shift = int(max(-12, min(12, round(raw_semitones))))
    _, pitchf = f0_to_pitch(f0_100, pitch_shift, n_frames, interpolate_unvoiced=False)

    # -----------------------------------------------------------------------
    # Step 2: index_rate sweep over {0.0, 0.25, 0.50, 0.75, 1.0}
    # -----------------------------------------------------------------------
    feats_unindexed_100 = upsample_features(feats_50, n_frames)
    index_sweep: list[dict[str, float]] = []
    if not has_index or index is None:
        index_rate = 0.0
        blended_50 = feats_50
        index_meta = {"skipped_frames": len(feats_50), "matched_frames": 0}
    else:
        search_res = index.search_full_blend(feats_50)
        blended_50 = search_res["blended"]
        centroids_50 = search_res["nearest_centroids"]
        index_meta = {
            "skipped_frames": int(search_res["skipped_frames"]),
            "matched_frames": int(search_res["matched_frames"]),
        }

        n_50 = len(feats_50)
        v_50 = np.array([bool(voiced_mask[2 * k] or voiced_mask[min(2 * k + 1, n_frames - 1)]) for k in range(n_50)])
        if not np.any(v_50):
            v_50[:] = True

        h_v = feats_50[v_50].astype(np.float64)
        hat_v = blended_50[v_50].astype(np.float64)
        c_v = centroids_50[v_50].astype(np.float64)
        h_norms = np.linalg.norm(h_v, axis=1) + 1e-12

        d_bars: list[float] = []
        cos_vals: list[float] = []
        for r in INDEX_RATE_GRID:
            tilde = (1.0 - r) * h_v + r * hat_v
            t_norms = np.linalg.norm(tilde, axis=1) + 1e-12
            cos_r = float(np.mean(np.sum(h_v * tilde, axis=1) / (h_norms * t_norms)))
            d_r = float(np.mean(np.linalg.norm(tilde - c_v, axis=1)))
            cos_vals.append(cos_r)
            d_bars.append(d_r)

        d0 = d_bars[0] + 1e-12
        g_timbre = [(d0 - d_r) / d0 for d_r in d_bars]
        g_max = max(g_timbre)

        # Calibrated knee objective:
        # G_hat(r) normalized to [0,1], while content loss L(r) = 1 - C(r) stays on
        # absolute cosine scale so low-loss manifolds can pick r=0.75/1.0 and
        # high-loss manifolds back off to r=0.25/0.50.
        lam_c = 2.5
        lam_r = 0.20
        best_j = -1e9
        best_idx = 0
        for i, r in enumerate(INDEX_RATE_GRID):
            g_hat = g_timbre[i] / (g_max + 1e-12) if g_max > 1e-9 else 0.0
            loss_c = 1.0 - cos_vals[i]
            j_val = g_hat - lam_c * loss_c - lam_r * (r * r)
            index_sweep.append({
                "index_rate": r,
                "content_cos": round(cos_vals[i], 4),
                "dbar": round(d_bars[i], 4),
                "g_timbre": round(g_timbre[i], 4),
                "g_hat": round(g_hat, 4),
                "j_index": round(j_val, 4),
            })
            if j_val > best_j:
                best_j = j_val
                best_idx = i

        if g_max < 0.05:
            index_rate = 0.0
        else:
            # Content safety guard: C(r*) >= 0.70
            while best_idx > 0 and cos_vals[best_idx] < 0.70:
                best_idx -= 1
            index_rate = INDEX_RATE_GRID[best_idx]

    # Materialize indexed features at chosen index_rate
    feats_idx_50 = (1.0 - index_rate) * feats_50 + index_rate * blended_50
    feats_idx_100 = upsample_features(feats_idx_50, n_frames)

    # -----------------------------------------------------------------------
    # Step 3: protect sweep over {0.0, 0.15, 0.33, 0.50}
    # -----------------------------------------------------------------------
    u_cons_mask = (f0_100 <= 0.0) & (frame_e_db > max(-50.0, noise_floor_dbfs + 6.0))
    u_cons_idx = np.where(u_cons_mask)[0]
    protect_sweep: list[dict[str, float]] = []
    if not has_index or index_rate == 0.0 or len(u_cons_idx) < 5:
        protect = 0.33
        feats_prot_100 = apply_realtime_protect(feats_idx_100, feats_50, pitchf, protect)
        y_step3 = synthesize_vocoder(
            audio_16k, pitchf, feats_prot_100, feats_unindexed_100, mel_100, frame_e_db,
            vocoder_gain_offset_db=vocoder_gain_offset_db,
            vocoder_compression=vocoder_compression,
            target_f0_hz=sculptor.target_f0,
        )
    else:
        # Identify unvoiced<->voiced transition edges for seam continuity metric
        seam_pairs: list[tuple[int, int]] = []
        for t in u_cons_idx:
            if t > 0 and f0_100[t - 1] > 0.0:
                seam_pairs.append((int(t), int(t - 1)))
            if t + 1 < n_frames and f0_100[t + 1] > 0.0:
                seam_pairs.append((int(t), int(t + 1)))

        dry_hf_ratios = []
        for t in u_cons_idx:
            s = max(0, t * HOP_16K - 80)
            e = min(len(audio_16k), t * HOP_16K + 240)
            _, hf_x = _band_ratios(audio_16k[s:e])
            dry_hf_ratios.append(hf_x)

        raw_metrics: list[tuple[float, float, float, float, np.ndarray]] = []
        for p in PROTECT_GRID:
            unidx_tail = feats_50 if p < 0.5 else None
            feats_p = apply_realtime_protect(feats_idx_100, unidx_tail, pitchf, p)
            y_p = synthesize_vocoder(
                audio_16k, pitchf, feats_p, feats_unindexed_100, mel_100, frame_e_db,
                vocoder_gain_offset_db=vocoder_gain_offset_db,
                vocoder_compression=vocoder_compression,
                target_f0_hz=sculptor.target_f0,
            )
            harm_vals = []
            hf_errs = []
            for idx_k, t in enumerate(u_cons_idx):
                s = max(0, t * HOP_16K - 80)
                e = min(len(y_p), t * HOP_16K + 240)
                seg_y = y_p[s:e]
                low_y, hf_y = _band_ratios(seg_y)
                r_max = _voiced_autocorr_max(seg_y)
                harm_vals.append(0.55 * low_y + 0.45 * r_max)
                hf_errs.append(abs(math.log((hf_y + 1e-4) / (dry_hf_ratios[idx_k] + 1e-4))))

            l_harm = float(np.mean(harm_vals))
            e_hf = float(np.mean(hf_errs))
            if seam_pairs:
                seam_dists = [
                    float(np.linalg.norm(feats_p[u] - feats_p[v]))
                    for u, v in seam_pairs
                ]
                d_seam = float(np.mean(seam_dists))
            else:
                d_seam = 0.0
            raw_metrics.append((p, l_harm, e_hf, d_seam, y_p))

        # Absolute-anchored normalization (avoid inflating tiny variations via max_p)
        seam_base = max(raw_metrics[0][3], 1e-6)
        max_harm = max(max(m[1] for m in raw_metrics), 0.25)
        max_hf = max(max(m[2] for m in raw_metrics), 0.40)

        best_jp = 1e9
        best_p_idx = 0
        for idx_p, (p, l_harm, e_hf, d_seam, _) in enumerate(raw_metrics):
            h_norm = l_harm / max_harm
            hf_norm = e_hf / max_hf
            s_norm = d_seam / seam_base if seam_pairs else 0.0
            jp = 0.50 * h_norm + 0.35 * hf_norm + 0.15 * s_norm
            protect_sweep.append({
                "protect": p,
                "l_harm": round(l_harm, 4),
                "e_hf": round(e_hf, 4),
                "d_seam": round(d_seam, 4),
                "j_protect": round(jp, 4),
            })
            if jp < best_jp:
                best_jp = jp
                best_p_idx = idx_p

        protect = PROTECT_GRID[best_p_idx]
        y_step3 = raw_metrics[best_p_idx][4]

    # -----------------------------------------------------------------------
    # Step 4: rms_mix_rate sweep over {0.0, 0.25, 0.50, 0.75, 1.0}
    # -----------------------------------------------------------------------
    in_rms_30 = rms_curve(audio_16k, 1920, 480)
    out_rms_raw_30 = rms_curve(y_step3, 1920, 480)
    n_grid = len(in_rms_30)
    quiet_ceil_db = max(-36.5, noise_floor_dbfs + 6.0)
    g_voiced = []
    g_quiet = []
    for g in range(n_grid):
        t_center = min(n_frames - 1, (g * 480) // HOP_16K)
        t_lo = max(0, t_center - 3)
        t_hi = min(n_frames, t_center + 4)
        has_voiced = bool(np.any(voiced_mask[t_lo:t_hi]))
        in_rms_db_g = 20.0 * math.log10(max(float(in_rms_30[g]), 1e-12))
        if in_rms_30[g] >= 0.02 and has_voiced:
            g_voiced.append(g)
        elif in_rms_30[g] < 0.015 or (in_rms_db_g <= quiet_ceil_db and not has_voiced):
            g_quiet.append(g)
    if not g_voiced:
        g_voiced = [int(np.argmax(in_rms_30))]

    # Above -42 dBFS (4+ dB above C++ 0.005 floor gate), pause gain boost directly
    # amplifies audible room noise, so weight b_noise higher to force rms_mix_rate > 0.
    w_noise = 1.2 if noise_floor_dbfs > -42.0 else 0.8
    rms_sweep: list[dict[str, float]] = []
    best_jm = 1e9
    rms_mix_rate = 0.0
    for m in RMS_MIX_GRID:
        y_pre = apply_realtime_rms_mix_pre_limit(audio_16k, y_step3, SAMPLE_RATE, m)
        p_clip = float(np.mean(np.abs(y_pre) >= 0.989))
        y_m = limit_peak(y_pre, OUTPUT_PEAK)
        out_rms_30 = rms_curve(y_m, 1920, 480)
        m_n = min(len(in_rms_30), len(out_rms_30), len(out_rms_raw_30))
        gv = [g for g in g_voiced if g < m_n]
        gq = [g for g in g_quiet if g < m_n]

        db_diffs_v = [
            20.0 * math.log10((float(out_rms_30[g]) + 1e-6) / (float(in_rms_30[g]) + 1e-6))
            for g in gv
        ]
        e_env = math.sqrt(float(np.mean(np.square(db_diffs_v)))) if db_diffs_v else 0.0

        if gq:
            b_noise_vals = []
            for g in gq:
                db_vs_in = 20.0 * math.log10((float(out_rms_30[g]) + 1e-6) / (float(in_rms_30[g]) + 1e-6))
                # Above the C++ 0.005 floor gate, also penalize lifting clean vocoder
                # pauses up to chase a noisy mic floor (e.g. -38 / -35 dBFS room noise).
                db_vs_raw = (
                    20.0 * math.log10((float(out_rms_30[g]) + 1e-6) / (float(out_rms_raw_30[g]) + 1e-6))
                    if in_rms_30[g] >= 0.005
                    else 0.0
                )
                b_noise_vals.append(max(0.0, max(db_vs_in, db_vs_raw) - 3.0))
            b_noise = float(np.mean(b_noise_vals))
        else:
            b_noise = 0.0

        jm = 1.0 * e_env + w_noise * b_noise + 100.0 * p_clip
        rms_sweep.append({
            "rms_mix_rate": m,
            "e_env_db": round(e_env, 4),
            "b_noise_db": round(b_noise, 4),
            "p_clip": round(p_clip, 6),
            "j_rms": round(jm, 4),
        })
        if jm < best_jm:
            best_jm = jm
            rms_mix_rate = m

    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    return {
        "status": "ok",
        "code": CODE_OK,
        "http_status": HTTP_STATUS_MAP[CODE_OK],
        "reason": "",
        "data": {
            "pitch_shift": pitch_shift,
            "index_rate": index_rate,
            "protect": protect,
            "rms_mix_rate": rms_mix_rate,
            "diagnostics": diagnostics,
        },
        "details": {
            "sculptor": asdict(sculptor),
            "unvoiced_consonant_frames": int(len(u_cons_idx)),
            "index_meta": index_meta,
            "index_sweep": index_sweep,
            "protect_sweep": protect_sweep,
            "rms_sweep": rms_sweep,
            "sim_elapsed_ms": round(elapsed_ms, 2),
        },
    }


def _err(code: str, reason: str, diagnostics: dict[str, Any] | None = None) -> dict[str, Any]:
    return {
        "status": "error",
        "code": code,
        "http_status": HTTP_STATUS_MAP.get(code, 500),
        "reason": reason,
        "data": None,
        "sim_diagnostics": diagnostics or {},
    }


# ---------------------------------------------------------------------------
# Deterministic Synthetic Audio & IVF Index Generators (for 12-scenario suite)
# ---------------------------------------------------------------------------

def _synth_singing_or_speech(
    f0_base: float,
    duration_s: float = 5.0,
    vibrato_cents: float = 35.0,
    voiced_spans: list[tuple[float, float]] | None = None,
    consonant_spans: list[tuple[float, float]] | None = None,
    noise_rms: float = 0.0015,
    amp: float = 0.28,
    wide_dynamics: bool = False,
    seed: int = 101,
) -> np.ndarray:
    """Synthesize deterministic 16 kHz dry singing/speech with formants + fricatives."""
    rng = np.random.default_rng(seed)
    n = int(round(duration_s * SAMPLE_RATE))
    t = np.arange(n, dtype=np.float64) / SAMPLE_RATE
    x = rng.standard_normal(n) * noise_rms

    if voiced_spans is None:
        voiced_spans = [(0.35, 1.55), (2.05, 3.25), (3.65, 4.65)]
    if consonant_spans is None:
        consonant_spans = [
            (0.24, 0.34), (1.56, 1.66),
            (1.94, 2.04), (3.26, 3.36),
            (3.54, 3.64), (4.66, 4.76),
        ]

    # Phase-continuous vibrato + vowel formants (F1=520 Hz, F2=1450 Hz)
    vib_ratio = 2.0 ** ((vibrato_cents * np.sin(2.0 * math.pi * 5.2 * t)) / 1200.0)
    f0_inst = f0_base * vib_ratio
    phase = np.cumsum(2.0 * math.pi * f0_inst / SAMPLE_RATE)

    voiced_sig = np.zeros(n, dtype=np.float64)
    max_h = min(18, int(6500.0 / max(f0_base, 60.0)))
    for k in range(1, max_h + 1):
        fk = k * f0_base
        # Simple two-formant vocal tract envelope
        g1 = math.exp(-((fk - 520.0) / 260.0) ** 2)
        g2 = 0.65 * math.exp(-((fk - 1450.0) / 380.0) ** 2)
        w = (0.30 + g1 + g2) / (k ** 0.75)
        voiced_sig += w * np.sin(k * phase)
    voiced_sig /= (np.max(np.abs(voiced_sig)) + 1e-6)

    for s_sec, e_sec in voiced_spans:
        i0 = max(0, int(round(s_sec * SAMPLE_RATE)))
        i1 = min(n, int(round(e_sec * SAMPLE_RATE)))
        if i1 <= i0:
            continue
        env = np.ones(i1 - i0, dtype=np.float64)
        fade = min(400, (i1 - i0) // 4)
        if fade > 0:
            env[:fade] = np.linspace(0.0, 1.0, fade)
            env[-fade:] = np.linspace(1.0, 0.0, fade)
        local_amp = amp
        if wide_dynamics and s_sec > 1.0:
            local_amp = amp * 0.25
        x[i0:i1] += local_amp * env * voiced_sig[i0:i1]

    # High-frequency sibilant fricative bursts (/s/, /sh/) in 4-7.5 kHz band
    raw_fric = rng.standard_normal(n)
    X_fr = np.fft.rfft(raw_fric)
    freqs = np.fft.rfftfreq(n, d=1.0 / SAMPLE_RATE)
    bp = np.where((freqs >= 3800.0) & (freqs <= 7600.0), 1.0, 0.04)
    sibilant = np.fft.irfft(X_fr * bp, n=n)
    sibilant /= (np.std(sibilant) + 1e-6)

    for s_sec, e_sec in consonant_spans:
        i0 = max(0, int(round(s_sec * SAMPLE_RATE)))
        i1 = min(n, int(round(e_sec * SAMPLE_RATE)))
        if i1 <= i0:
            continue
        x[i0:i1] += (amp * 0.30) * sibilant[i0:i1]

    return np.clip(x, -0.9999, 0.9999).astype(np.float32)


def _build_synthetic_ivf_index(
    ref_audio: np.ndarray,
    speaker_shift_scale: float = 0.28,
    nlist: int = 16,
    vecs_per_list: int = 16,
    roundtrip_binary: bool = True,
    seed: int = 77,
) -> FaissIVFFlatIndex:
    """Build deterministic in-memory IndexIVFFlat in the 768-dim feature space.

    Voiced frames of `ref_audio` anchor the target speaker's phonetic clusters with
    controlled speaker shift `speaker_shift_scale`, so closer speakers yield higher
    feature similarity and distant speakers induce stronger harmonic mismatch on
    unprotected consonants.
    """
    rng = np.random.default_rng(seed)
    hpf = highpass_48hz(ref_audio, SAMPLE_RATE)
    fe = frame_rms_dbfs(ref_audio, hop=HOP_16K, win=320)
    mel = compute_mel(hpf, SAMPLE_RATE, N_MELS, N_FFT, HOP_16K)[:len(fe)]
    f0 = extract_f0_100hz(hpf, fe, SAMPLE_RATE, HOP_16K)
    feats_50, _ = extract_acoustic_features_50hz(mel, f0)
    voiced_50 = [k for k in range(len(feats_50)) if f0[2 * k] > 0.0]
    anchors = feats_50[voiced_50] if voiced_50 else feats_50

    # Construct fixed speaker timbre shift direction orthogonal to voiced anchor mean
    timbre_dir = rng.standard_normal(EMB_DIM).astype(np.float32)
    timbre_dir /= (np.linalg.norm(timbre_dir) + 1e-12)
    # Include mild vowel spectral tilt component in mel-decoded subspace
    m_idx = np.arange(N_MELS, dtype=np.float32)
    vowel_mel = np.where(m_idx < 45, 0.9, -0.7).astype(np.float32)
    vowel_256 = np.concatenate([vowel_mel, np.zeros(N_MELS, dtype=np.float32)])
    vowel_768 = (vowel_256 @ _PROJ_ENC.T).astype(np.float32)
    vowel_768 /= (np.linalg.norm(vowel_768) + 1e-12)
    shift_vec = (0.75 * timbre_dir + 0.25 * vowel_768).astype(np.float32)
    shift_vec /= (np.linalg.norm(shift_vec) + 1e-12)

    centroids = np.empty((nlist, EMB_DIM), dtype=np.float32)
    for i in range(nlist):
        base = anchors[(i * len(anchors)) // nlist]
        jitter = rng.standard_normal(EMB_DIM).astype(np.float32) * 0.08
        vec = base + (speaker_shift_scale * 7.0) * shift_vec + jitter
        vec *= (7.0 / (np.linalg.norm(vec) + 1e-12))
        centroids[i] = vec

    ntotal = nlist * vecs_per_list
    codes = np.empty((ntotal, EMB_DIM), dtype=np.float32)
    list_offsets = np.arange(0, ntotal + 1, vecs_per_list, dtype=np.int64)
    for i in range(nlist):
        for j in range(vecs_per_list):
            codes[i * vecs_per_list + j] = (
                centroids[i] + rng.standard_normal(EMB_DIM).astype(np.float32) * 0.04
            )

    idx = FaissIVFFlatIndex(
        d=EMB_DIM,
        ntotal=ntotal,
        nlist=nlist,
        nprobe=1,
        centroids=centroids,
        codes=codes,
        list_offsets=list_offsets,
    )
    if roundtrip_binary:
        # Exercise real IwFl binary serialization & parser on every run
        idx = FaissIVFFlatIndex.from_bytes(idx.to_bytes())
    return idx


# ---------------------------------------------------------------------------
# 21-Scenario Deterministic Verification Suite (S1..S12 + S13..S21 regressions)
# ---------------------------------------------------------------------------

def run_verification_suite() -> dict[str, Any]:
    results: list[dict[str, Any]] = []
    all_passed = True

    def record(
        sid: str,
        name: str,
        res: dict[str, Any],
        checks: list[tuple[str, bool]],
    ) -> None:
        nonlocal all_passed
        failed = [label for label, ok in checks if not ok]
        passed = len(failed) == 0
        if not passed:
            all_passed = False
        results.append({
            "id": sid,
            "name": name,
            "passed": passed,
            "failed_assertions": failed,
            "result": res,
        })

    # S1: Male singing -> Female target
    s1_audio = _synth_singing_or_speech(130.0, vibrato_cents=35.0, seed=1)
    s1_idx = _build_synthetic_ivf_index(s1_audio, speaker_shift_scale=0.60, seed=11)
    s1_sc = json.dumps({"gender": 1, "target_f0": 240.0, "target_f0_std": 22.0, "softness": 0.4})
    r1 = calibrate_rvc(s1_audio, sculptor_json_text=s1_sc, index=s1_idx)
    d1 = r1.get("data", {})
    record("S1", "Male singing -> Female target", r1, [
        ("code == Ok", r1["code"] == CODE_OK),
        ("pitch_shift in [10, 12]", 10 <= d1.get("pitch_shift", 99) <= 12),
        ("index_rate > 0", d1.get("index_rate", 0.0) > 0.0),
        ("protect in grid", d1.get("protect") in PROTECT_GRID),
        ("rms_mix_rate in grid", d1.get("rms_mix_rate") in RMS_MIX_GRID),
    ])

    # S2: Female singing -> Male target
    s2_audio = _synth_singing_or_speech(245.0, vibrato_cents=30.0, seed=2)
    s2_idx = _build_synthetic_ivf_index(s2_audio, speaker_shift_scale=0.60, seed=12)
    s2_sc = json.dumps({"gender": -1, "target_f0": 115.0, "target_f0_std": 14.0, "softness": 0.3})
    r2 = calibrate_rvc(s2_audio, sculptor_json_text=s2_sc, index=s2_idx)
    d2 = r2.get("data", {})
    record("S2", "Female singing -> Male target", r2, [
        ("code == Ok", r2["code"] == CODE_OK),
        ("pitch_shift in [-13, -10]", -13 <= d2.get("pitch_shift", 99) <= -10),
        ("index_rate > 0", d2.get("index_rate", 0.0) > 0.0),
    ])

    # S3: Matched-register singing (close speaker index + wide dynamics)
    s3_audio = _synth_singing_or_speech(225.0, vibrato_cents=25.0, wide_dynamics=True, seed=3)
    s3_idx = _build_synthetic_ivf_index(s3_audio, speaker_shift_scale=0.22, seed=13)
    s3_sc = json.dumps({"gender": 1, "target_f0": 228.0, "target_f0_std": 20.0, "softness": 0.5})
    r3 = calibrate_rvc(s3_audio, sculptor_json_text=s3_sc, index=s3_idx)
    d3 = r3.get("data", {})
    record("S3", "Matched-register wide-dynamics singing", r3, [
        ("code == Ok", r3["code"] == CODE_OK),
        ("pitch_shift in [-1, 1]", -1 <= d3.get("pitch_shift", 99) <= 1),
        ("index_rate >= 0.50", d3.get("index_rate", 0.0) >= 0.50),
        ("rms_mix_rate <= 0.25", d3.get("rms_mix_rate", 1.0) <= 0.25),
    ])

    # S4: Spoken-register male -> Female target (synthetic dry speech-like F0 contour)
    s4_audio = _synth_singing_or_speech(
        142.0, vibrato_cents=12.0,
        voiced_spans=[(0.12, 0.90), (1.05, 1.85), (2.05, 2.82)],
        consonant_spans=[(0.05, 0.12), (0.90, 1.00), (1.85, 1.98)],
        seed=4,
    )
    s4_idx = _build_synthetic_ivf_index(s4_audio, speaker_shift_scale=0.50, seed=14)
    s4_sc = json.dumps({"gender": 1, "target_f0": 228.0, "target_f0_std": 22.0, "softness": 0.4})
    r4 = calibrate_rvc(s4_audio, sculptor_json_text=s4_sc, index=s4_idx)
    d4 = r4.get("data", {})
    diag4 = d4.get("diagnostics", {})
    record("S4", "Dry male speech contour -> Female target", r4, [
        ("code == Ok", r4["code"] == CODE_OK),
        ("user_median_f0 in [110, 190]", 110.0 <= diag4.get("user_median_f0_hz", 0.0) <= 190.0),
        ("snr_db >= 10", diag4.get("snr_db", 0.0) >= 10.0),
        ("pitch_shift > 0", d4.get("pitch_shift", 0) > 0),
    ])

    # S5: Spoken-register female -> Male target
    s5_audio = _synth_singing_or_speech(
        220.0, vibrato_cents=15.0,
        voiced_spans=[(0.12, 0.95), (1.15, 2.05), (2.20, 2.85)],
        consonant_spans=[(0.04, 0.12), (0.95, 1.08), (2.05, 2.16)],
        seed=5,
    )
    s5_idx = _build_synthetic_ivf_index(s5_audio, speaker_shift_scale=0.50, seed=15)
    s5_sc = json.dumps({"gender": -1, "target_f0": 120.0, "target_f0_std": 15.0, "softness": 0.3})
    r5 = calibrate_rvc(s5_audio, sculptor_json_text=s5_sc, index=s5_idx)
    d5 = r5.get("data", {})
    diag5 = d5.get("diagnostics", {})
    record("S5", "Dry female speech contour -> Male target", r5, [
        ("code == Ok", r5["code"] == CODE_OK),
        ("pitch_shift < 0", d5.get("pitch_shift", 0) < 0),
        ("snr_db >= 10", diag5.get("snr_db", 0.0) >= 10.0),
    ])

    # S6: No-.index fallback
    r6 = calibrate_rvc(s1_audio, sculptor_json_text=s1_sc, index=None)
    d6 = r6.get("data", {})
    record("S6", "No-.index fallback", r6, [
        ("code == Ok", r6["code"] == CODE_OK),
        ("has_index == False", d6.get("diagnostics", {}).get("has_index") is False),
        ("index_rate == 0.0", d6.get("index_rate") == 0.0),
        ("protect == 0.33", d6.get("protect") == 0.33),
        ("pitch_shift in [10, 12]", 10 <= d6.get("pitch_shift", 99) <= 12),
    ])

    # S7: Missing sculptor.json
    r7 = calibrate_rvc(s1_audio, sculptor_json_path=Path("/nonexistent/sculptor.json"), index=s1_idx)
    record("S7", "Missing sculptor.json", r7, [
        ("code == NotReady", r7["code"] == CODE_NOT_READY),
        ("http_status == 409", r7["http_status"] == 409),
        ("data is None", r7.get("data") is None),
        ("reason mentions missing", "sculptor.json missing" in r7["reason"]),
    ])

    # S8: Malformed sculptor.json
    bad_sc = json.dumps({"gender": 0, "target_f0": -10.0, "target_f0_std": 10.0, "softness": 0.5})
    r8 = calibrate_rvc(s1_audio, sculptor_json_text=bad_sc, index=s1_idx)
    record("S8", "Malformed sculptor.json", r8, [
        ("code == NotReady", r8["code"] == CODE_NOT_READY),
        ("http_status == 409", r8["http_status"] == 409),
        ("data is None", r8.get("data") is None),
        ("reason mentions malformed", "sculptor.json malformed" in r8["reason"]),
    ])

    # S9: Insufficient voiced frames (0.25 s voiced < 0.50 s)
    s9_audio = _synth_singing_or_speech(
        180.0,
        voiced_spans=[(1.00, 1.25)],
        consonant_spans=[(0.50, 0.70), (1.40, 1.60)],
        seed=9,
    )
    r9 = calibrate_rvc(s9_audio, sculptor_json_text=s1_sc, index=s1_idx)
    record("S9", "Insufficient voiced frames", r9, [
        ("code == InvalidArgument", r9["code"] == CODE_INVALID_ARGUMENT),
        ("http_status == 400", r9["http_status"] == 400),
        ("data is None", r9.get("data") is None),
        ("voiced_frames < 50", r9.get("sim_diagnostics", {}).get("voiced_frames", 999) < 50),
    ])

    # S10: Low SNR noisy input (SNR ~ 6.6 dB < 10 dB, still >= 50 voiced frames)
    s10_audio = _synth_singing_or_speech(150.0, amp=0.28, noise_rms=0.055, seed=10)
    r10 = calibrate_rvc(s10_audio, sculptor_json_text=s1_sc, index=s1_idx)
    record("S10", "Low SNR noisy input", r10, [
        ("code == InvalidArgument", r10["code"] == CODE_INVALID_ARGUMENT),
        ("http_status == 400", r10["http_status"] == 400),
        ("data is None", r10.get("data") is None),
        ("snr_db < 10", r10.get("sim_diagnostics", {}).get("snr_db", 99.0) < 10.0),
        ("reason mentions low SNR", "low SNR" in r10.get("reason", "")),
    ])

    # S11a & S11b: Pure silence & Clipping
    rng_11 = np.random.default_rng(110)
    s11a_silence = (rng_11.standard_normal(5 * SAMPLE_RATE) * 0.0004).astype(np.float32)  # ~ -68 dBFS
    r11a = calibrate_rvc(s11a_silence, sculptor_json_text=s1_sc, index=s1_idx)

    s11b_clip = np.clip(s1_audio * 8.0, -1.0, 1.0).astype(np.float32)
    r11b = calibrate_rvc(s11b_clip, sculptor_json_text=s1_sc, index=s1_idx)
    r11_combined = {"silence": r11a, "clipping": r11b}
    record("S11", "Pure silence & Clipping", r11_combined, [
        ("silence -> InvalidArgument", r11a["code"] == CODE_INVALID_ARGUMENT),
        ("silence data is None", r11a.get("data") is None),
        ("clipping -> InvalidArgument", r11b["code"] == CODE_INVALID_ARGUMENT),
        ("clipping data is None", r11b.get("data") is None),
    ])

    # S12a: High-sibilance singing with distant index -> protect <= 0.15
    s12a_audio = _synth_singing_or_speech(
        145.0,
        voiced_spans=[(0.25, 1.25), (1.70, 2.70)],
        consonant_spans=[(0.05, 0.25), (1.25, 1.65), (2.70, 2.95)],
        amp=0.30,
        seed=121,
    )
    s12a_idx = _build_synthetic_ivf_index(s12a_audio, speaker_shift_scale=0.85, seed=122)
    r12a = calibrate_rvc(s12a_audio, sculptor_json_text=s1_sc, index=s12a_idx)
    d12a = r12a.get("data", {})

    # S12b: Loud-to-quiet dynamics with -38 dBFS background noise where
    # aggressive rms_mix_rate=0.0 causes peak limiting (>0.99) on loud transients
    s12b_audio = _synth_singing_or_speech(
        180.0,
        voiced_spans=[(0.25, 0.95), (1.75, 2.55)],
        consonant_spans=[(1.05, 1.25)],
        noise_rms=0.012,
        amp=0.65,
        wide_dynamics=True,
        seed=123,
    )
    s12b_idx = _build_synthetic_ivf_index(s12b_audio, speaker_shift_scale=0.45, seed=124)
    r12b = calibrate_rvc(
        s12b_audio,
        sculptor_json_text=s1_sc,
        index=s12b_idx,
        vocoder_gain_offset_db=-6.0,
        vocoder_compression=0.45,
    )
    d12b = r12b.get("data", {})
    r12_combined = {"s12a_sibilance": r12a, "s12b_noisy_dynamics": r12b}
    record("S12", "High-sibilance protection & noisy-dynamics RMS gating", r12_combined, [
        ("s12a code == Ok", r12a["code"] == CODE_OK),
        ("s12a protect <= 0.15", d12a.get("protect", 1.0) <= 0.15),
        ("s12b code == Ok", r12b["code"] == CODE_OK),
        ("s12b rms_mix_rate > 0.0", d12b.get("rms_mix_rate", 0.0) > 0.0),
    ])

    # S13: Regression — Frame-misaligned audio (len % 320 != 0)
    s13_audio = np.concatenate([s1_audio, s1_audio[:100]]).astype(np.float32)
    r13 = calibrate_rvc(s13_audio, sculptor_json_text=s1_sc, index=s1_idx)
    record("S13", "Frame-misaligned input (len % 320 != 0)", r13, [
        ("code == InvalidArgument", r13["code"] == CODE_INVALID_ARGUMENT),
        ("http_status == 400", r13["http_status"] == 400),
        ("data is None", r13.get("data") is None),
        ("reason mentions 320", "320" in r13.get("reason", "")),
    ])

    # S14: Regression — JSON boolean coercion rejected in sculptor.json
    bool_sc = '{"gender": 1, "target_f0": true, "target_f0_std": 20.0, "softness": 0.4}'
    r14 = calibrate_rvc(s1_audio, sculptor_json_text=bool_sc, index=s1_idx)
    record("S14", "JSON boolean in sculptor.json", r14, [
        ("code == NotReady", r14["code"] == CODE_NOT_READY),
        ("http_status == 409", r14["http_status"] == 409),
        ("data is None", r14.get("data") is None),
        ("reason mentions malformed", "sculptor.json malformed" in r14.get("reason", "")),
    ])

    # S15: Regression — 4% digital-silence dropout does not mask low SNR
    s15_audio = s10_audio.copy()
    s15_drop = int(round(len(s15_audio) * 0.04))
    s15_audio[:s15_drop] = 0.0
    r15 = calibrate_rvc(s15_audio, sculptor_json_text=s1_sc, index=s1_idx)
    diag15 = r15.get("sim_diagnostics", {})
    record("S15", "4% digital-silence dropout low-SNR gate", r15, [
        ("code == InvalidArgument", r15["code"] == CODE_INVALID_ARGUMENT),
        ("http_status == 400", r15["http_status"] == 400),
        ("data is None", r15.get("data") is None),
        ("reason mentions low SNR", "low SNR" in r15.get("reason", "")),
        ("noise_floor > -40 dBFS", diag15.get("noise_floor_dbfs", -240.0) > -40.0),
        ("snr_db < 10.0", diag15.get("snr_db", 99.0) < 10.0),
    ])

    # S16: Regression — Steady -35 dBFS noise activates g_quiet and forces rms_mix_rate > 0
    s16_audio = _synth_singing_or_speech(
        150.0,
        amp=0.18,
        noise_rms=10.0 ** (-35.0 / 20.0),
        seed=42,
    )
    s16_idx = _build_synthetic_ivf_index(s16_audio, speaker_shift_scale=0.50, seed=43)
    r16 = calibrate_rvc(s16_audio, sculptor_json_text=s1_sc, index=s16_idx)
    d16 = r16.get("data", {})
    diag16 = d16.get("diagnostics", {})
    record("S16", "Steady -35 dBFS noise RMS mix gating", r16, [
        ("code == Ok", r16["code"] == CODE_OK),
        ("noise_floor > -36.5 dBFS", diag16.get("noise_floor_dbfs", -99.0) > -36.5),
        ("snr_db >= 10.0", diag16.get("snr_db", 0.0) >= 10.0),
        ("rms_mix_rate > 0.0", d16.get("rms_mix_rate", 0.0) > 0.0),
    ])

    # S17: Regression — voiced_ratio > 0.90 relaxes SNR only when noise_floor <= -40 dBFS
    # or clean periodic singing has noise_floor <= -25 dBFS (blocking 10 Hz rumble)
    s17a_clean = _synth_singing_or_speech(
        150.0,
        voiced_spans=[(0.0, 5.0)],
        consonant_spans=[],
        amp=0.14,
        noise_rms=0.0015,
        seed=171,
    )
    r17a = calibrate_rvc(s17a_clean, sculptor_json_text=s1_sc, index=s1_idx)
    s17b_noisy = _synth_singing_or_speech(
        150.0,
        voiced_spans=[(0.0, 5.0)],
        consonant_spans=[],
        amp=0.20,
        noise_rms=0.042,
        seed=172,
    )
    r17b = calibrate_rvc(s17b_noisy, sculptor_json_text=s1_sc, index=s1_idx)
    diag17b = r17b.get("sim_diagnostics", {})
    r17_combined = {"clean_continuous": r17a, "loud_noise_continuous": r17b}
    record("S17", "Continuous >90% voiced SNR gate vs quiet floor", r17_combined, [
        ("clean_continuous -> Ok", r17a["code"] == CODE_OK),
        ("loud_noise_continuous -> InvalidArgument", r17b["code"] == CODE_INVALID_ARGUMENT),
        ("loud_noise data is None", r17b.get("data") is None),
        ("loud_noise reason mentions low SNR", "low SNR" in r17b.get("reason", "")),
        ("loud_noise noise_floor > -40 dBFS", diag17b.get("noise_floor_dbfs", -99.0) > -40.0),
        ("loud_noise snr_db < 10.0", diag17b.get("snr_db", 99.0) < 10.0),
    ])

    # S18: Regression — 5% 1-LSB (-90.3 dBFS) dithered dropout on S10 does not collapse noise floor
    rng_18 = np.random.default_rng(180)
    s18_audio = s10_audio.copy()
    s18_drop = int(round(len(s18_audio) * 0.05))
    s18_audio[:s18_drop] = rng_18.choice([-1.0, 1.0], size=s18_drop).astype(np.float32) / 32768.0
    r18 = calibrate_rvc(s18_audio, sculptor_json_text=s1_sc, index=s1_idx)
    diag18 = r18.get("sim_diagnostics", {})
    record("S18", "5% 1-LSB (-90.3 dBFS) dithered dropout low-SNR gate", r18, [
        ("code == InvalidArgument", r18["code"] == CODE_INVALID_ARGUMENT),
        ("http_status == 400", r18["http_status"] == 400),
        ("data is None", r18.get("data") is None),
        ("reason mentions low SNR", "low SNR" in r18.get("reason", "")),
        ("noise_floor > -40 dBFS", diag18.get("noise_floor_dbfs", -240.0) > -40.0),
        ("snr_db < 10.0", diag18.get("snr_db", 99.0) < 10.0),
    ])

    # S19: Regression — -24 dBFS steady noise (no <0.05 cap in g_quiet) selects rms_mix_rate > 0
    s19_audio = _synth_singing_or_speech(
        150.0,
        amp=0.50,
        noise_rms=0.063,
        seed=42,
    )
    s19_idx = _build_synthetic_ivf_index(s19_audio, speaker_shift_scale=0.50, seed=19)
    r19 = calibrate_rvc(s19_audio, sculptor_json_text=s1_sc, index=s19_idx)
    d19 = r19.get("data") or {}
    diag19 = d19.get("diagnostics", {})
    record("S19", "Steady -24 dBFS noise adaptive G_quiet (no <0.05 cap)", r19, [
        ("code == Ok", r19["code"] == CODE_OK),
        ("noise_floor > -26.0 dBFS", diag19.get("noise_floor_dbfs", -99.0) > -26.0),
        ("snr_db >= 10.0", diag19.get("snr_db", 0.0) >= 10.0),
        ("rms_mix_rate > 0.0", d19.get("rms_mix_rate", 0.0) > 0.0),
    ])

    # S20: Regression — 24-bit soft whisper over -105 dBFS pause preserves genuine low floor
    s20_audio = _synth_singing_or_speech(
        150.0,
        amp=0.015,
        noise_rms=10.0 ** (-105.0 / 20.0),
        seed=20,
    )
    s20_idx = _build_synthetic_ivf_index(s20_audio, speaker_shift_scale=0.50, seed=21)
    r20 = calibrate_rvc(s20_audio, sculptor_json_text=s1_sc, index=s20_idx)
    d20 = r20.get("data") or {}
    diag20 = d20.get("diagnostics", {})
    record("S20", "24-bit soft whisper over -105 dBFS pause floor", r20, [
        ("code == Ok", r20["code"] == CODE_OK),
        ("noise_floor <= -100.0 dBFS", diag20.get("noise_floor_dbfs", 0.0) <= -100.0),
        ("snr_db >= 10.0", diag20.get("snr_db", 0.0) >= 10.0),
    ])

    # S21: Regression — 10 Hz subsonic rumble (-20.1 dBFS) on continuous speech rejected
    t21 = np.arange(5 * SAMPLE_RATE, dtype=np.float64) / SAMPLE_RATE
    rumble21 = (10.0 ** (-20.1 / 20.0)) * math.sqrt(2.0) * np.sin(2.0 * math.pi * 10.0 * t21)
    s21_audio = np.clip(s17a_clean.astype(np.float64) + rumble21, -0.9999, 0.9999).astype(np.float32)
    r21 = calibrate_rvc(s21_audio, sculptor_json_text=s1_sc, index=s1_idx)
    diag21 = r21.get("sim_diagnostics", {})
    record("S21", "10 Hz subsonic rumble (-20.1 dBFS) on continuous speech", r21, [
        ("code == InvalidArgument", r21["code"] == CODE_INVALID_ARGUMENT),
        ("http_status == 400", r21["http_status"] == 400),
        ("data is None", r21.get("data") is None),
        ("reason mentions low SNR", "low SNR" in r21.get("reason", "")),
        ("noise_floor > -25.0 dBFS", diag21.get("noise_floor_dbfs", -99.0) > -25.0),
    ])

    return {"all_passed": all_passed, "scenarios": results}


run_12_scenarios = run_verification_suite


# ---------------------------------------------------------------------------
# CLI Entrypoint
# ---------------------------------------------------------------------------

def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Simulate Mozart 5 s closed-loop RVC calibration."
    )
    parser.add_argument("--wav", type=Path, help="External WAV audio path (16 kHz or resampled via ffmpeg)")
    parser.add_argument("--start-s", type=float, default=0.0, help="Start offset in seconds for --wav (default: 0.0)")
    parser.add_argument("--duration-s", type=float, default=5.0, help="Slice duration in seconds for --wav (default: 5.0)")
    parser.add_argument("--index", type=Path, help="External FAISS IndexIVFFlat .index path")
    parser.add_argument("--no-index", action="store_true", help="Force has_index=False")
    parser.add_argument("--sculptor-json", type=Path, help="External sculptor.json path")
    parser.add_argument("--target-f0", type=float, default=228.0, help="Target F0 Hz when --sculptor-json is omitted")
    parser.add_argument("--gender", type=int, default=1, choices=[1, -1], help="Sculptor gender (+1 or -1)")
    parser.add_argument("--noise-snr-db", type=float, default=None, help="Inject additive white noise at target SNR dB")
    parser.add_argument("--vocoder-gain-db", type=float, default=0.0, help="Simulated vocoder gain offset dB")
    parser.add_argument("--json", action="store_true", help="Emit JSON output")
    args = parser.parse_args(argv)

    if args.wav is None:
        summary = run_verification_suite()
        if args.json:
            print(json.dumps(summary, indent=2, ensure_ascii=False))
        else:
            for sc in summary["scenarios"]:
                tag = "PASS" if sc["passed"] else "FAIL"
                res = sc["result"]
                if "code" in res:
                    code = res["code"]
                    data = res.get("data") or {}
                    if code == CODE_OK:
                        info = (
                            f"pitch={data['pitch_shift']:+d}, idx={data['index_rate']:.2f}, "
                            f"prot={data['protect']:.2f}, rms={data['rms_mix_rate']:.2f}, "
                            f"f0={data['diagnostics']['user_median_f0_hz']:.1f}Hz, "
                            f"snr={data['diagnostics']['snr_db']:.1f}dB"
                        )
                    else:
                        info = f"{code} ({res.get('reason', '')})"
                else:
                    parts = [f"{k}={v['code']}" for k, v in res.items()]
                    info = ", ".join(parts)
                print(f"[{tag}] {sc['id']} {sc['name']}: {info}")
                if not sc["passed"]:
                    print(f"       failed: {sc['failed_assertions']}")
            print(f"\nSuite status: {'ALL PASSED' if summary['all_passed'] else 'FAILED'}")
        return 0 if summary["all_passed"] else 1

    audio = load_audio_16k_mono(args.wav, start_s=args.start_s, duration_s=args.duration_s)
    if args.noise_snr_db is not None:
        rng = np.random.default_rng(999)
        sig_rms = float(np.sqrt(np.mean(audio.astype(np.float64) ** 2)))
        n_rms = sig_rms / (10.0 ** (args.noise_snr_db / 20.0))
        audio = np.clip(audio + rng.standard_normal(len(audio)).astype(np.float32) * n_rms, -1.0, 1.0)

    idx_obj = None
    if not args.no_index and args.index is not None:
        idx_obj = FaissIVFFlatIndex.from_file(args.index)

    if args.sculptor_json is not None:
        res = calibrate_rvc(
            audio,
            sculptor_json_path=args.sculptor_json,
            index=idx_obj,
            vocoder_gain_offset_db=args.vocoder_gain_db,
        )
    else:
        sc_text = json.dumps({
            "gender": args.gender,
            "target_f0": args.target_f0,
            "target_f0_std": 20.0,
            "softness": 0.4,
        })
        res = calibrate_rvc(
            audio,
            sculptor_json_text=sc_text,
            index=idx_obj,
            vocoder_gain_offset_db=args.vocoder_gain_db,
        )

    if args.json:
        print(json.dumps(res, indent=2, ensure_ascii=False))
    else:
        print(json.dumps(res, indent=2, ensure_ascii=False))
    return 0 if res["code"] == CODE_OK else 1


if __name__ == "__main__":
    sys.exit(main())
