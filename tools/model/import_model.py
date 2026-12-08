#!/usr/bin/env python3
"""Single-entry offline RVC model importer for Mozart (SPEC-13).

Validates a single `.pth` file or `.zip` archive, inspects the RVC v2 F0
checkpoint with `weights_only=True`, generates `config.json`, exports offline
dynamic and realtime split ONNX graphs, and compiles TensorRT engines for the
generator without rebuilding shared HuBERT/RMVPE feature engines.

Emits single-line JSON events on stdout so `mozart-daemon` can track progress
reliably. All child process output is redirected to stderr or temporary build
logs and never mixed into stdout.
"""

import argparse
from collections import deque
from dataclasses import dataclass
import json
import math
import os
from pathlib import Path
import pickle
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import zipfile
import zlib

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from build_dynamic_engines import DEFAULT_TIER, TIERS  # noqa: E402
from build_realtime_engines import (  # noqa: E402
    build as build_realtime_engine,
    validate_fixed_shapes,
)
from realtime_chain_params import (  # noqa: E402
    derive_geometry,
    load_params,
    trtexec_flags,
)
from trtexec import resolve as resolve_trtexec  # noqa: E402

MODEL_ID_PATTERN = re.compile(r"^[a-z0-9][a-z0-9-]{0,63}\Z")
WINDOWS_DRIVE_PATTERN = re.compile(r"^[A-Za-z]:")

DEFAULT_MAX_EXTRACT_BYTES = 1024 * 1024 * 1024  # 1 GiB
DEFAULT_MAX_EXTRACT_FILES = 256
EXTRACT_CHUNK_SIZE = 1024 * 1024  # 1 MiB
SUBPROCESS_TIMEOUT_SECONDS = 1800

MIN_CHECKPOINT_CONFIG_LEN = 18
SUPPORTED_SAMPLE_RATES = frozenset({32000, 40000, 48000})
REQUIRED_EMB_CHANNELS = 768
SUPPORTED_AVATAR_EXTS = frozenset({".png", ".jpg", ".jpeg", ".webp"})
SCULPTOR_REQUIRED_KEYS = frozenset({"gender", "target_f0", "target_f0_std", "softness"})

# Single-source baseline Sculptor prosody presets derived from optional voice_hint
# when neither bundled sculptor assets nor explicit sculptor_params are supplied.
VOICE_HINT_SCULPTOR_DEFAULTS: dict[str, dict[str, int | float]] = {
    "female": {
        "gender": 1,
        "target_f0": 230.0,
        "target_f0_std": 2.6,
        "softness": 0.70,
    },
    "male": {
        "gender": -1,
        "target_f0": 122.0,
        "target_f0_std": 2.5,
        "softness": 0.35,
    },
    "child": {
        "gender": 1,
        "target_f0": 265.0,
        "target_f0_std": 2.8,
        "softness": 0.78,
    },
    "neutral": {
        "gender": 1,
        "target_f0": 175.0,
        "target_f0_std": 2.4,
        "softness": 0.55,
    },
}

EXIT_OK = 0
EXIT_BUILD_ERROR = 1
EXIT_INVALID_ARGUMENT = 2


class ImportErrorBase(Exception):
    """Structured error mapped to a stdout JSON error event and exit code."""

    def __init__(self, reason: str, *, code: str, exit_code: int) -> None:
        super().__init__(reason)
        self.reason = reason
        self.code = code
        self.exit_code = exit_code


class ValidationError(ImportErrorBase):
    """Input, archive safety, or checkpoint contract violation."""

    def __init__(self, reason: str) -> None:
        super().__init__(
            reason,
            code="InvalidArgument",
            exit_code=EXIT_INVALID_ARGUMENT,
        )


class BuildError(ImportErrorBase):
    """Toolchain, ONNX export, or TensorRT compilation failure."""

    def __init__(self, reason: str, *, code: str = "InferenceFailed") -> None:
        super().__init__(reason, code=code, exit_code=EXIT_BUILD_ERROR)


@dataclass(frozen=True)
class PreparedInputs:
    pth_path: Path
    index_path: Path | None
    sculptor_onnx: Path | None
    sculptor_json: Path | None
    extracted_avatar: Path | None


@dataclass(frozen=True)
class CheckpointInfo:
    version: str
    f0: bool
    sample_rate: int
    emb_channels: int
    spk_count: int


class _ImportArgumentParser(argparse.ArgumentParser):
    """ArgumentParser that converts CLI syntax errors into ValidationError."""

    def error(self, message: str) -> None:
        raise ValidationError(message)


def emit_event(payload: dict) -> None:
    print(
        json.dumps(payload, ensure_ascii=False, separators=(",", ":")),
        flush=True,
    )


def emit_stage(stage: str, percent: int, detail: str) -> None:
    emit_event({
        "event": "stage",
        "stage": stage,
        "percent": percent,
        "detail": detail,
    })


def emit_done(
    model_id: str,
    info: CheckpointInfo,
    inputs: PreparedInputs,
    *,
    preserve_avatar: bool,
    has_sculptor: bool | None = None,
    has_sculptor_json: bool | None = None,
) -> None:
    effective_has_sculptor = (
        inputs.sculptor_onnx is not None
        if has_sculptor is None
        else has_sculptor
    )
    effective_has_sculptor_json = (
        inputs.sculptor_json is not None
        if has_sculptor_json is None
        else has_sculptor_json
    )
    emit_event({
        "event": "done",
        "model_id": model_id,
        "sample_rate": info.sample_rate,
        "emb_channels": info.emb_channels,
        "has_index": inputs.index_path is not None,
        "has_sculptor": effective_has_sculptor,
        "has_sculptor_json": effective_has_sculptor_json,
        "extracted_avatar": (
            str(inputs.extracted_avatar)
            if preserve_avatar and inputs.extracted_avatar is not None
            else None
        ),
    })


def emit_error(code: str, reason: str) -> None:
    emit_event({"event": "error", "code": code, "reason": reason})


def _format_error_detail(
    exc: BaseException, *redact_paths: Path | None
) -> str:
    """Return a path-safe error detail while writing the raw error to stderr."""
    raw = str(exc)
    if isinstance(exc, OSError):
        sys.stderr.write(f"[import-error] {raw}\n")
        sys.stderr.flush()
        return exc.strerror or "I/O error"
    sanitized = raw
    for path in redact_paths:
        if path is None:
            continue
        path_str = str(path)
        label = path.name or "file"
        if path_str and path_str != label and path_str in sanitized:
            sanitized = sanitized.replace(path_str, label)
    if sanitized != raw:
        sys.stderr.write(f"[import-error] {raw}\n")
        sys.stderr.flush()
    return sanitized


def validate_model_id(model_id: str) -> str:
    if not MODEL_ID_PATTERN.fullmatch(model_id):
        raise ValidationError(
            f"invalid model_id {model_id!r}; expected {MODEL_ID_PATTERN.pattern}"
        )
    return model_id


def _parse_safe_zip_parts(raw_name: str) -> list[str] | None:
    """Validate a zip entry path and return relative parts, or None to skip."""
    if "\x00" in raw_name:
        raise ValidationError(f"zip entry contains NUL byte: {raw_name!r}")
    if raw_name.startswith(("/", "\\")):
        raise ValidationError(f"zip entry uses absolute path: {raw_name}")
    if WINDOWS_DRIVE_PATTERN.match(raw_name):
        raise ValidationError(f"zip entry uses drive prefix: {raw_name}")

    normalized = raw_name.replace("\\", "/")
    raw_segments = normalized.split("/")
    if any(segment == ".." for segment in raw_segments):
        raise ValidationError(f"zip entry escapes target directory: {raw_name}")

    if normalized.endswith("/"):
        return None
    parts = [segment for segment in raw_segments if segment not in ("", ".")]
    if not parts:
        return None
    if parts[0] == "__MACOSX":
        return None
    if any(part.startswith(".") for part in parts):
        return None
    return parts


def safe_extract_zip(
    zip_path: Path,
    dest_dir: Path,
    max_extract_bytes: int = DEFAULT_MAX_EXTRACT_BYTES,
    max_extract_files: int = DEFAULT_MAX_EXTRACT_FILES,
) -> list[Path]:
    """Extract a zip archive safely with streaming byte/file caps."""
    dest_dir.mkdir(parents=True, exist_ok=True)
    dest_root = dest_dir.resolve()
    extracted: list[Path] = []
    seen_destinations: set[Path] = set()
    total_bytes = 0

    try:
        with zipfile.ZipFile(zip_path, "r") as zf:
            for info in zf.infolist():
                mode = info.external_attr >> 16
                file_type = stat.S_IFMT(mode)
                if file_type == stat.S_IFLNK:
                    raise ValidationError(
                        f"zip contains symbolic link: {info.filename}"
                    )
                if file_type not in (0, stat.S_IFREG, stat.S_IFDIR):
                    raise ValidationError(
                        f"zip contains unsupported entry type: {info.filename}"
                    )

                parts = _parse_safe_zip_parts(info.filename)
                if info.is_dir() or parts is None:
                    continue

                if len(extracted) >= max_extract_files:
                    raise ValidationError(
                        f"zip file count exceeds limit ({max_extract_files})"
                    )

                dest = dest_root.joinpath(*parts)
                if dest in seen_destinations:
                    raise ValidationError(
                        f"zip contains duplicate entry: {info.filename}"
                    )
                seen_destinations.add(dest)

                try:
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    with zf.open(info, "r") as src, dest.open("wb") as dst:
                        while True:
                            remaining = max_extract_bytes - total_bytes
                            read_size = min(EXTRACT_CHUNK_SIZE, remaining + 1)
                            chunk = src.read(read_size)
                            if not chunk:
                                break
                            total_bytes += len(chunk)
                            if total_bytes > max_extract_bytes:
                                raise ValidationError(
                                    "zip extracted size exceeds limit "
                                    f"({max_extract_bytes} bytes)"
                                )
                            dst.write(chunk)
                except (
                    zipfile.BadZipFile,
                    zipfile.LargeZipFile,
                    zlib.error,
                    RuntimeError,
                    EOFError,
                    NotImplementedError,
                    IsADirectoryError,
                    NotADirectoryError,
                    FileExistsError,
                ) as exc:
                    detail = _format_error_detail(exc, dest, dest_root)
                    raise ValidationError(
                        f"failed to extract zip entry {info.filename!r}: {detail}"
                    ) from exc

                extracted.append(dest)
    except (zipfile.BadZipFile, zipfile.LargeZipFile) as exc:
        sys.stderr.write(
            f"[import-error] invalid zip archive {zip_path}: {exc}\n"
        )
        sys.stderr.flush()
        detail = _format_error_detail(exc, zip_path)
        raise ValidationError(
            f"invalid zip archive {zip_path.name!r}: {detail}"
        ) from exc

    return extracted


def _select_avatar(extracted_files: list[Path]) -> Path | None:
    images = [
        path
        for path in extracted_files
        if path.suffix.lower() in SUPPORTED_AVATAR_EXTS
    ]
    if len(images) == 1:
        return images[0]
    named = [path for path in images if path.stem.lower() == "avatar"]
    if len(named) == 1:
        return named[0]
    return None


def _require_finite_number(data: dict, key: str) -> float:
    if key not in data:
        raise ValidationError(f"sculptor.json missing required field {key!r}")
    value = data[key]
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ValidationError(f"sculptor.json field {key!r} must be a number")
    result = float(value)
    if not math.isfinite(result):
        raise ValidationError(f"sculptor.json field {key!r} must be finite")
    return result


def _validate_sculptor_dict(
    data: object, *, strict_keys: bool = False
) -> dict[str, int | float]:
    if not isinstance(data, dict):
        raise ValidationError("sculptor.json must be a JSON object")

    if strict_keys:
        unknown = sorted(set(data.keys()) - SCULPTOR_REQUIRED_KEYS)
        if unknown:
            raise ValidationError(
                f"sculptor.json contains unknown field(s): {', '.join(unknown)}"
            )

    if "gender" not in data:
        raise ValidationError("sculptor.json missing required field 'gender'")
    gender = data["gender"]
    if isinstance(gender, bool) or not isinstance(gender, int) or gender not in (1, -1):
        raise ValidationError("sculptor.json field 'gender' must be integer +1 or -1")

    target_f0 = _require_finite_number(data, "target_f0")
    target_f0_std = _require_finite_number(data, "target_f0_std")
    softness = _require_finite_number(data, "softness")
    if target_f0 <= 0.0:
        raise ValidationError("sculptor.json field 'target_f0' must be > 0")
    if target_f0_std < 0.0:
        raise ValidationError("sculptor.json field 'target_f0_std' must be >= 0")
    if not 0.0 <= softness <= 1.0:
        raise ValidationError(
            "sculptor.json field 'softness' must be within [0.0, 1.0]"
        )
    return {
        "gender": gender,
        "target_f0": target_f0,
        "target_f0_std": target_f0_std,
        "softness": softness,
    }


def parse_sculptor_json_data(raw: str) -> dict[str, int | float]:
    try:
        data = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise ValidationError(f"invalid --sculptor-json-data: {exc.msg}") from exc
    return _validate_sculptor_dict(data, strict_keys=True)


def _validate_sculptor_json(path: Path) -> None:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ValidationError(
            f"invalid sculptor.json: {_format_error_detail(exc, path)}"
        ) from exc
    _validate_sculptor_dict(data)


def validate_sculptor_onnx(
    model_path: Path, front_frames: int, emb_channels: int
) -> None:
    """Validate fixed input shapes of an optional bundled sculptor.onnx."""
    try:
        import onnx
    except ImportError as exc:
        raise BuildError(
            f"onnx package is required to validate sculptor.onnx: {exc}",
            code="Internal",
        ) from exc

    decode_errors: list[type[BaseException]] = [OSError, ValueError, RuntimeError]
    try:
        from google.protobuf.message import DecodeError

        decode_errors.append(DecodeError)
    except ImportError:
        pass

    try:
        model = onnx.load(str(model_path))
    except tuple(decode_errors) as exc:
        raise ValidationError(
            f"invalid sculptor.onnx: {_format_error_detail(exc, model_path)}"
        ) from exc

    dims_by_name: dict[str, list[int]] = {}
    for inp in model.graph.input:
        dims = [d.dim_value for d in inp.type.tensor_type.shape.dim]
        if any(d <= 0 for d in dims):
            raise ValidationError(
                f"sculptor.onnx input {inp.name!r} has a dynamic dim; "
                "sculptor requires fixed shapes"
            )
        dims_by_name[inp.name] = dims

    expected = {
        "hubert_upsampled": [1, front_frames, emb_channels],
        "intent_signals": [1, front_frames, 4],
        "cond": [1, 4],
    }
    for name, expected_shape in expected.items():
        actual = dims_by_name.get(name)
        if actual != expected_shape:
            raise ValidationError(
                f"sculptor.onnx input {name!r} shape {actual} != {expected_shape}"
            )


def prepare_inputs(
    source: Path,
    work_dir: Path,
    explicit_index: Path | None = None,
    max_extract_bytes: int = DEFAULT_MAX_EXTRACT_BYTES,
    max_extract_files: int = DEFAULT_MAX_EXTRACT_FILES,
) -> PreparedInputs:
    """Validate source and optional index, unpacking zip archives when needed."""
    if not source.is_file():
        sys.stderr.write(f"[import-error] source file not found: {source}\n")
        sys.stderr.flush()
        raise ValidationError(f"source file not found: {source.name}")

    if explicit_index is not None:
        if not explicit_index.is_file():
            sys.stderr.write(
                f"[import-error] index file not found: {explicit_index}\n"
            )
            sys.stderr.flush()
            raise ValidationError(
                f"index file not found: {explicit_index.name}"
            )
        if explicit_index.suffix.lower() != ".index":
            sys.stderr.write(
                f"[import-error] index file must have .index extension: {explicit_index}\n"
            )
            sys.stderr.flush()
            raise ValidationError(
                f"index file must have .index extension: {explicit_index.name}"
            )

    suffix = source.suffix.lower()
    if suffix == ".pth":
        return PreparedInputs(
            pth_path=source,
            index_path=explicit_index,
            sculptor_onnx=None,
            sculptor_json=None,
            extracted_avatar=None,
        )
    if suffix != ".zip":
        raise ValidationError(
            f"unsupported source extension {source.suffix!r}; expected .pth or .zip"
        )

    extracted = safe_extract_zip(
        source,
        work_dir / "extracted",
        max_extract_bytes=max_extract_bytes,
        max_extract_files=max_extract_files,
    )

    pth_files = [path for path in extracted if path.suffix.lower() == ".pth"]
    if len(pth_files) == 0:
        raise ValidationError("archive contains no .pth model file")
    if len(pth_files) > 1:
        raise ValidationError(
            f"archive contains {len(pth_files)} .pth files; expected exactly 1"
        )

    if explicit_index is not None:
        index_path: Path | None = explicit_index
    else:
        index_files = [
            path for path in extracted if path.suffix.lower() == ".index"
        ]
        if len(index_files) > 1:
            raise ValidationError(
                f"archive contains {len(index_files)} .index files; expected at most 1"
            )
        index_path = index_files[0] if index_files else None

    sculptor_onnx_files = [
        path for path in extracted if path.name.lower() == "sculptor.onnx"
    ]
    sculptor_json_files = [
        path for path in extracted if path.name.lower() == "sculptor.json"
    ]
    if len(sculptor_onnx_files) > 1 or len(sculptor_json_files) > 1:
        raise ValidationError(
            "archive contains multiple sculptor.onnx or sculptor.json files"
        )
    if bool(sculptor_onnx_files) != bool(sculptor_json_files):
        raise ValidationError(
            "sculptor.onnx and sculptor.json must appear as a pair"
        )
    sculptor_onnx = sculptor_onnx_files[0] if sculptor_onnx_files else None
    sculptor_json = sculptor_json_files[0] if sculptor_json_files else None
    if sculptor_onnx is not None and sculptor_json is not None:
        if sculptor_onnx.stat().st_size == 0:
            raise ValidationError("sculptor.onnx must not be empty")
        _validate_sculptor_json(sculptor_json)

    return PreparedInputs(
        pth_path=pth_files[0],
        index_path=index_path,
        sculptor_onnx=sculptor_onnx,
        sculptor_json=sculptor_json,
        extracted_avatar=_select_avatar(extracted),
    )


def validate_checkpoint(checkpoint: object) -> CheckpointInfo:
    """Validate an already loaded RVC checkpoint object."""
    if not isinstance(checkpoint, dict):
        raise ValidationError("checkpoint root must be a dictionary")

    version = checkpoint.get("version")
    if version != "v2":
        raise ValidationError(
            f"unsupported RVC version {version!r}; Mozart requires 'v2'"
        )

    f0_raw = checkpoint.get("f0", 1)
    if isinstance(f0_raw, bool):
        f0_enabled = f0_raw
    elif isinstance(f0_raw, int):
        f0_enabled = f0_raw == 1
    else:
        f0_enabled = False
    if not f0_enabled:
        raise ValidationError(
            "Mozart requires an F0-enabled RVC checkpoint (f0=1)"
        )

    config = checkpoint.get("config")
    if (
        not isinstance(config, (list, tuple))
        or len(config) < MIN_CHECKPOINT_CONFIG_LEN
    ):
        raise ValidationError(
            "checkpoint config must be a sequence with at least "
            f"{MIN_CHECKPOINT_CONFIG_LEN} items"
        )

    raw_sr = config[-1]
    if isinstance(raw_sr, bool) or not isinstance(raw_sr, int):
        raise ValidationError(f"invalid checkpoint sampling_rate: {raw_sr!r}")
    if raw_sr not in SUPPORTED_SAMPLE_RATES:
        supported = ", ".join(str(sr) for sr in sorted(SUPPORTED_SAMPLE_RATES))
        raise ValidationError(
            f"unsupported sampling_rate {raw_sr}; expected one of: {supported}"
        )

    weight = checkpoint.get("weight")
    if not isinstance(weight, dict):
        raise ValidationError("checkpoint missing weight dictionary")
    emb_g = weight.get("emb_g.weight")
    emb_g_shape = getattr(emb_g, "shape", None)
    if emb_g is None or not emb_g_shape or len(emb_g_shape) < 1:
        raise ValidationError("checkpoint missing weight['emb_g.weight']")
    spk_count = int(emb_g_shape[0])
    if spk_count <= 0:
        raise ValidationError(
            f"invalid speaker count in emb_g.weight: {spk_count}"
        )

    emb_channels = REQUIRED_EMB_CHANNELS
    emb_phone = weight.get("enc_p.emb_phone.weight")
    if emb_phone is not None:
        emb_phone_shape = getattr(emb_phone, "shape", None)
        if not emb_phone_shape or len(emb_phone_shape) < 2:
            raise ValidationError(
                "invalid shape for weight['enc_p.emb_phone.weight']"
            )
        emb_channels = int(emb_phone_shape[1])
        if emb_channels != REQUIRED_EMB_CHANNELS:
            raise ValidationError(
                f"unsupported emb_channels {emb_channels}; "
                f"Mozart RVC v2 requires {REQUIRED_EMB_CHANNELS}"
            )

    return CheckpointInfo(
        version="v2",
        f0=True,
        sample_rate=raw_sr,
        emb_channels=emb_channels,
        spk_count=spk_count,
    )


def probe_checkpoint(pth_path: Path) -> CheckpointInfo:
    """Safely load a `.pth` checkpoint with weights_only=True and validate it."""
    try:
        import torch
    except ImportError as exc:
        raise BuildError(
            f"PyTorch is required to inspect checkpoints: {exc}",
            code="Internal",
        ) from exc

    try:
        checkpoint = torch.load(
            pth_path, map_location="cpu", weights_only=True
        )
    except (
        OSError,
        EOFError,
        ValueError,
        TypeError,
        RuntimeError,
        AttributeError,
        pickle.UnpicklingError,
        zipfile.BadZipFile,
    ) as exc:
        raise ValidationError(
            "failed to safely load checkpoint (weights_only=True): "
            f"{_format_error_detail(exc, pth_path)}"
        ) from exc

    return validate_checkpoint(checkpoint)


def build_config_dict(info: CheckpointInfo) -> dict:
    return {
        "version": info.version,
        "f0": info.f0,
        "data": {"sampling_rate": info.sample_rate},
        "model": {"emb_channels": info.emb_channels},
        "spk": {"id": 0, "count": info.spk_count},
    }


def write_config_json(output_dir: Path, info: CheckpointInfo) -> Path:
    config_path = output_dir / "config.json"
    config_path.write_text(
        json.dumps(build_config_dict(info), indent=2) + "\n",
        encoding="utf-8",
    )
    return config_path


def build_export_dynamic_command(
    pth_path: Path, output_onnx: Path, rvc_source: Path
) -> list[str]:
    return [
        sys.executable,
        str(SCRIPT_DIR / "export_generator_onnx.py"),
        str(pth_path),
        "--output",
        str(output_onnx),
        "--rvc-source",
        str(rvc_source),
        "--dynamic-time",
    ]


def build_export_split_command(
    pth_path: Path,
    front_onnx: Path,
    decoder_onnx: Path,
    rvc_source: Path,
) -> list[str]:
    return [
        sys.executable,
        str(SCRIPT_DIR / "export_generator_split_onnx.py"),
        str(pth_path),
        "--front-output",
        str(front_onnx),
        "--decoder-output",
        str(decoder_onnx),
        "--rvc-source",
        str(rvc_source),
    ]


def build_dynamic_engine_command(
    generator_onnx: Path,
    generator_engine: Path,
    model_config: Path,
    model_id: str,
    tier: str,
    manifest_path: Path | None = None,
    trtexec_path: Path | None = None,
) -> list[str]:
    command = [
        sys.executable,
        str(SCRIPT_DIR / "build_dynamic_engines.py"),
        "--generator",
        str(generator_onnx),
        "--generator-engine",
        str(generator_engine),
        "--model-config",
        str(model_config),
        "--model-id",
        model_id,
        "--generator-only",
        "--tier",
        tier,
    ]
    if manifest_path is not None:
        command.extend(["--manifest", str(manifest_path)])
    if trtexec_path is not None:
        command.extend(["--trtexec", str(trtexec_path)])
    return command


def _terminate_process(
    proc: subprocess.Popen, grace_seconds: float = 2.0
) -> None:
    if proc.poll() is not None:
        return
    try:
        proc.terminate()
    except ProcessLookupError:
        return
    try:
        proc.wait(timeout=grace_seconds)
    except subprocess.TimeoutExpired:
        try:
            proc.kill()
        except ProcessLookupError:
            return
        proc.wait()


def run_logged_subprocess(
    command: list[str],
    step_name: str,
    timeout: float = SUBPROCESS_TIMEOUT_SECONDS,
) -> None:
    """Run a child process while forwarding all output to stderr."""
    tail: deque[str] = deque(maxlen=20)
    try:
        proc = subprocess.Popen(
            command,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            errors="replace",
        )
    except OSError as exc:
        raise BuildError(
            f"failed to start {step_name}: {_format_error_detail(exc)}"
        ) from exc

    assert proc.stdout is not None
    timed_out = False

    def _kill_on_timeout() -> None:
        nonlocal timed_out
        timed_out = True
        _terminate_process(proc)

    timer = threading.Timer(timeout, _kill_on_timeout)
    timer.start()
    try:
        for line in proc.stdout:
            sys.stderr.write(line)
            sys.stderr.flush()
            stripped = line.strip()
            if stripped:
                tail.append(stripped)
        returncode = proc.wait()
    finally:
        timer.cancel()
        proc.stdout.close()
        if proc.poll() is None:
            _terminate_process(proc)

    if timed_out:
        raise BuildError(f"{step_name} timed out after {timeout}s")

    if returncode != 0:
        detail = tail[-1] if tail else f"exit code {returncode}"
        raise BuildError(f"{step_name} failed (exit {returncode}): {detail}")


def _read_log_tail(log_path: Path) -> str:
    try:
        lines = [
            line.strip()
            for line in log_path.read_text(
                encoding="utf-8", errors="replace"
            ).splitlines()
            if line.strip()
        ]
    except OSError:
        return ""
    return lines[-1] if lines else ""


def _require_artifact(path: Path, label: str) -> None:
    if not path.is_file() or path.stat().st_size == 0:
        sys.stderr.write(f"[import-error] missing or empty {label}: {path}\n")
        sys.stderr.flush()
        raise BuildError(f"missing or empty {label}: {path.name}")


def compile_realtime_engines(
    front_onnx: Path,
    decoder_onnx: Path,
    front_engine: Path,
    decoder_engine: Path,
    sample_rate: int,
    trtexec_bin: str,
    log_dir: Path,
) -> None:
    """Validate and compile only the per-model realtime front/decoder engines."""
    params = load_params()
    geom = derive_geometry(params, output_sample_rate=sample_rate)
    mel_bands = int(params["model_contract"]["rmvpe_mel_bands"])
    extra = trtexec_flags(params)

    targets = (
        ("front", front_onnx, front_engine, 45),
        ("decoder", decoder_onnx, decoder_engine, 60),
    )
    for role, onnx_path, engine_path, percent in targets:
        emit_stage(
            "compiling_realtime",
            percent,
            f"Compiling realtime {role} engine",
        )
        try:
            validate_fixed_shapes(onnx_path, role, geom, mel_bands)
        except ImportError as exc:
            raise BuildError(
                f"onnx package is required to validate realtime shapes: {exc}",
                code="Internal",
            ) from exc
        except (ValueError, OSError) as exc:
            raise BuildError(
                f"realtime {role} shape validation failed: "
                f"{_format_error_detail(exc, onnx_path)}"
            ) from exc

        log_path = log_dir / f"{engine_path.stem}-build.log"
        try:
            with log_path.open("w", encoding="utf-8") as log_file:
                build_realtime_engine(
                    trtexec_bin,
                    onnx_path,
                    engine_path,
                    extra,
                    log_stream=log_file,
                )
        except (
            subprocess.CalledProcessError,
            subprocess.TimeoutExpired,
            OSError,
        ) as exc:
            detail = _read_log_tail(log_path) or _format_error_detail(
                exc, onnx_path, engine_path
            )
            sys.stderr.write(f"[realtime-{role}] {detail}\n")
            sys.stderr.flush()
            raise BuildError(
                f"realtime {role} engine build failed: {detail}"
            ) from exc

        _require_artifact(engine_path, f"realtime {role} engine")


def copy_optional_assets(
    inputs: PreparedInputs, output_dir: Path, model_id: str
) -> None:
    if inputs.index_path is not None:
        dst = output_dir / f"{model_id}.index"
        if inputs.index_path.resolve() != dst.resolve():
            shutil.copy2(inputs.index_path, dst)

    if inputs.sculptor_onnx is not None and inputs.sculptor_json is not None:
        shutil.copy2(inputs.sculptor_onnx, output_dir / "sculptor.onnx")
        shutil.copy2(inputs.sculptor_json, output_dir / "sculptor.json")


def _is_regular_non_symlink_file(path: Path) -> bool:
    try:
        st = os.lstat(path)
    except OSError:
        return False
    return stat.S_ISREG(st.st_mode) and st.st_size > 0


def _write_json_atomic(path: Path, payload: dict) -> None:
    text = json.dumps(payload, indent=2) + "\n"
    fd, tmp_name = tempfile.mkstemp(
        prefix=f".{path.name}.", suffix=".tmp", dir=str(path.parent)
    )
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(text)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp_path, path)
    except BaseException:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def _create_relative_symlink(
    link_path: Path, target_file: Path, link_base_dir: Path
) -> None:
    rel_target = os.path.relpath(str(target_file.resolve()), str(link_base_dir))
    if link_path.is_symlink() or link_path.exists():
        link_path.unlink()
    os.symlink(rel_target, link_path)


def discover_shared_sculptor_donor(
    shared_root: Path,
    front_frames: int,
    emb_channels: int,
    *,
    exclude_dirs: set[Path] | None = None,
) -> tuple[Path, Path | None] | None:
    """Find a compatible regular non-symlink sculptor.onnx (and sibling engine).

    Search order:
    1. `<shared_root>/_shared/sculptor.onnx`
    2. `<shared_root>/sculptor.onnx`
    3. Sorted regular non-symlink non-hidden sibling directories under `<shared_root>`
    """
    if not shared_root.is_dir():
        return None
    excluded = exclude_dirs or set()
    candidates: list[Path] = [
        shared_root / "_shared" / "sculptor.onnx",
        shared_root / "sculptor.onnx",
    ]
    try:
        children = sorted(shared_root.iterdir(), key=lambda p: p.name)
    except OSError:
        children = []
    for entry in children:
        if entry.name == "_shared" or entry.name.startswith("."):
            continue
        try:
            st = os.lstat(entry)
        except OSError:
            continue
        if not stat.S_ISDIR(st.st_mode):
            continue
        if entry.resolve() in excluded:
            continue
        candidates.append(entry / "sculptor.onnx")

    for candidate in candidates:
        if not _is_regular_non_symlink_file(candidate):
            continue
        try:
            validate_sculptor_onnx(candidate, front_frames, emb_channels)
        except (ValidationError, BuildError, OSError) as exc:
            sys.stderr.write(
                f"[sculptor-donor] skipping incompatible donor {candidate}: {exc}\n"
            )
            sys.stderr.flush()
            continue
        sibling_engine = candidate.parent / "sculptor.engine"
        donor_engine = (
            sibling_engine
            if _is_regular_non_symlink_file(sibling_engine)
            else None
        )
        return (candidate, donor_engine)
    return None


def provision_sculptor_assets(
    inputs: PreparedInputs,
    output_dir: Path,
    info: CheckpointInfo,
    *,
    sculptor_override: dict[str, int | float] | None,
    voice_hint: str | None,
    shared_sculptor_dir: Path | None,
    final_dir: Path | None,
) -> tuple[bool, bool]:
    """Provision sculptor.json and shared sculptor.onnx/engine symlinks per SPEC-13.

    Precedence:
    1. Bundled sculptor.onnx + sculptor.json in archive -> keep untouched.
    2. Explicit --sculptor-json-data or --voice-hint -> write sculptor.json and
       create relative symlinks to a compatible shared donor when available.
    3. Neither -> do not fabricate sculptor.json or link sculptor.onnx.
    """
    if inputs.sculptor_onnx is not None and inputs.sculptor_json is not None:
        return (True, True)

    if sculptor_override is not None:
        params = dict(sculptor_override)
    elif voice_hint is not None:
        params = dict(VOICE_HINT_SCULPTOR_DEFAULTS[voice_hint])
    else:
        return (False, False)

    _write_json_atomic(output_dir / "sculptor.json", params)

    shared_root = (
        shared_sculptor_dir
        if shared_sculptor_dir is not None
        else output_dir.parent
    )
    if final_dir is not None:
        link_base = final_dir.parent.resolve() / final_dir.name
    else:
        link_base = output_dir.resolve()
    exclude_dirs = {output_dir.resolve(), link_base}

    rt_geom = derive_geometry(load_params(), output_sample_rate=info.sample_rate)
    donor = discover_shared_sculptor_donor(
        shared_root,
        rt_geom.front_frames,
        info.emb_channels,
        exclude_dirs=exclude_dirs,
    )
    if donor is None:
        return (False, True)

    donor_onnx, donor_engine = donor
    _create_relative_symlink(output_dir / "sculptor.onnx", donor_onnx, link_base)
    if donor_engine is not None:
        _create_relative_symlink(
            output_dir / "sculptor.engine", donor_engine, link_base
        )
    return (True, True)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = _ImportArgumentParser(description=__doc__)
    parser.add_argument(
        "--source",
        type=Path,
        required=True,
        help="Input .pth checkpoint or .zip model archive",
    )
    parser.add_argument(
        "--index",
        type=Path,
        default=None,
        help="Optional standalone .index file (overrides .index inside .zip)",
    )
    parser.add_argument(
        "--model-id",
        required=True,
        help="Model identifier matching ^[a-z0-9][a-z0-9-]{0,63}$",
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        default=None,
        help="Staging output directory (required unless --check-only)",
    )
    parser.add_argument(
        "--rvc-source",
        type=Path,
        default=None,
        help="Path to upstream RVC source tree (falls back to RVC_SOURCE)",
    )
    parser.add_argument(
        "--trtexec",
        type=Path,
        default=None,
        help="Optional explicit trtexec executable path",
    )
    parser.add_argument(
        "--tier",
        choices=sorted(TIERS),
        default=DEFAULT_TIER,
        help="File-chain dynamic engine tier (default: %(default)s)",
    )
    parser.add_argument(
        "--sculptor-json-data",
        type=str,
        default=None,
        help=(
            "Optional JSON object with 4 Sculptor params "
            "(gender, target_f0, target_f0_std, softness)"
        ),
    )
    parser.add_argument(
        "--voice-hint",
        choices=sorted(VOICE_HINT_SCULPTOR_DEFAULTS),
        default=None,
        help="Optional voice hint fallback used to derive baseline sculptor.json",
    )
    parser.add_argument(
        "--shared-sculptor-dir",
        type=Path,
        default=None,
        help=(
            "Optional models root searched for compatible shared sculptor.onnx "
            "(defaults to --output-dir parent)"
        ),
    )
    parser.add_argument(
        "--final-dir",
        type=Path,
        default=None,
        help=(
            "Optional final installed model directory when --output-dir is a "
            "staging path renamed on publish (used as relative symlink base)"
        ),
    )
    parser.add_argument(
        "--max-extract-bytes",
        type=int,
        default=DEFAULT_MAX_EXTRACT_BYTES,
        help="Maximum decompressed bytes allowed for .zip archives",
    )
    parser.add_argument(
        "--max-extract-files",
        type=int,
        default=DEFAULT_MAX_EXTRACT_FILES,
        help="Maximum extracted file count allowed for .zip archives",
    )
    parser.add_argument(
        "--check-only",
        action="store_true",
        help="Only unpack, validate archive safety and .pth metadata, then exit",
    )
    parser.add_argument(
        "--work-dir",
        type=Path,
        default=None,
        help=(
            "Optional temporary extraction directory; auto-created and cleaned "
            "if omitted (extracted_avatar is only preserved and reported when "
            "--work-dir is explicitly provided)"
        ),
    )
    return parser.parse_args(argv)


def run_import(args: argparse.Namespace) -> None:
    model_id = validate_model_id(args.model_id)
    if args.max_extract_bytes <= 0:
        raise ValidationError("--max-extract-bytes must be positive")
    if args.max_extract_files <= 0:
        raise ValidationError("--max-extract-files must be positive")
    sculptor_override = (
        parse_sculptor_json_data(args.sculptor_json_data)
        if args.sculptor_json_data is not None
        else None
    )

    rvc_source: Path | None = None
    output_dir: Path | None = args.output_dir
    if not args.check_only:
        if output_dir is None:
            raise ValidationError(
                "--output-dir is required unless --check-only is set"
            )
        env_rvc = os.environ.get("RVC_SOURCE")
        rvc_source = args.rvc_source or (Path(env_rvc) if env_rvc else None)
        if rvc_source is None:
            raise ValidationError(
                "--rvc-source (or RVC_SOURCE environment variable) is required"
            )
        if not rvc_source.is_dir():
            sys.stderr.write(
                f"[import-error] RVC source directory not found: {rvc_source}\n"
            )
            sys.stderr.flush()
            raise ValidationError("RVC source directory not found")

    auto_work_dir = args.work_dir is None
    work_dir = (
        Path(tempfile.mkdtemp(prefix=f"mozart-import-{model_id}-"))
        if auto_work_dir
        else args.work_dir
    )
    try:
        if not auto_work_dir:
            work_dir.mkdir(parents=True, exist_ok=True)
        emit_stage("preflight", 5, "Validating input archive and checkpoint")
        inputs = prepare_inputs(
            args.source,
            work_dir,
            explicit_index=args.index,
            max_extract_bytes=args.max_extract_bytes,
            max_extract_files=args.max_extract_files,
        )
        info = probe_checkpoint(inputs.pth_path)

        if inputs.sculptor_onnx is not None:
            rt_geom = derive_geometry(
                load_params(), output_sample_rate=info.sample_rate
            )
            validate_sculptor_onnx(
                inputs.sculptor_onnx, rt_geom.front_frames, info.emb_channels
            )

        if args.check_only:
            emit_done(
                model_id, info, inputs, preserve_avatar=not auto_work_dir
            )
            return

        assert output_dir is not None and rvc_source is not None

        try:
            trtexec_bin = resolve_trtexec(args.trtexec)
        except SystemExit as exc:
            sys.stderr.write(f"[import-error] {exc}\n")
            sys.stderr.flush()
            raise BuildError(
                "trtexec executable not found", code="Internal"
            ) from exc

        output_dir.mkdir(parents=True, exist_ok=True)
        config_path = write_config_json(output_dir, info)

        dynamic_onnx = output_dir / f"{model_id}.onnx"
        front_onnx = output_dir / f"{model_id}-front.onnx"
        decoder_onnx = output_dir / f"{model_id}-decoder.onnx"
        front_engine = output_dir / f"{model_id}-front.engine"
        decoder_engine = output_dir / f"{model_id}-decoder.engine"
        dynamic_engine = output_dir / f"{model_id}.engine"

        emit_stage("exporting", 15, "Exporting offline dynamic generator ONNX")
        run_logged_subprocess(
            build_export_dynamic_command(
                inputs.pth_path, dynamic_onnx, rvc_source
            ),
            "dynamic generator export",
        )
        _require_artifact(dynamic_onnx, "dynamic generator onnx")

        emit_stage("exporting", 30, "Exporting realtime split generator ONNX")
        run_logged_subprocess(
            build_export_split_command(
                inputs.pth_path, front_onnx, decoder_onnx, rvc_source
            ),
            "realtime split generator export",
        )
        _require_artifact(front_onnx, "realtime front onnx")
        _require_artifact(decoder_onnx, "realtime decoder onnx")

        compile_realtime_engines(
            front_onnx,
            decoder_onnx,
            front_engine,
            decoder_engine,
            info.sample_rate,
            trtexec_bin,
            work_dir,
        )

        emit_stage(
            "compiling_file",
            75,
            f"Compiling offline dynamic generator engine (tier={args.tier})",
        )
        dynamic_build_log = output_dir / f"{model_id}-build.log"
        try:
            run_logged_subprocess(
                build_dynamic_engine_command(
                    dynamic_onnx,
                    dynamic_engine,
                    config_path,
                    model_id,
                    args.tier,
                    manifest_path=work_dir / "file-build-manifest.json",
                    trtexec_path=args.trtexec,
                ),
                "offline dynamic engine build",
            )
        except BuildError as exc:
            trtexec_tail = _read_log_tail(dynamic_build_log)
            if trtexec_tail:
                sys.stderr.write(f"[offline-engine] {trtexec_tail}\n")
                sys.stderr.flush()
                raise BuildError(
                    f"offline dynamic engine build failed: {trtexec_tail}"
                ) from exc
            raise
        finally:
            if dynamic_build_log.exists():
                if not auto_work_dir:
                    shutil.move(
                        str(dynamic_build_log),
                        str(work_dir / dynamic_build_log.name),
                    )
                else:
                    dynamic_build_log.unlink()

        _require_artifact(dynamic_engine, "offline dynamic generator engine")

        emit_stage("compiling_file", 95, "Copying optional model assets")
        copy_optional_assets(inputs, output_dir, model_id)
        has_sculptor, has_sculptor_json = provision_sculptor_assets(
            inputs,
            output_dir,
            info,
            sculptor_override=sculptor_override,
            voice_hint=args.voice_hint,
            shared_sculptor_dir=args.shared_sculptor_dir,
            final_dir=args.final_dir,
        )

        emit_done(
            model_id,
            info,
            inputs,
            preserve_avatar=not auto_work_dir,
            has_sculptor=has_sculptor,
            has_sculptor_json=has_sculptor_json,
        )
    finally:
        if auto_work_dir and work_dir.exists():
            shutil.rmtree(work_dir, ignore_errors=True)


def main(argv: list[str] | None = None) -> int:
    try:
        args = parse_args(argv)
        run_import(args)
        return EXIT_OK
    except ImportErrorBase as exc:
        emit_error(exc.code, exc.reason)
        return exc.exit_code
    except OSError as exc:
        emit_error("Internal", _format_error_detail(exc))
        return EXIT_BUILD_ERROR


if __name__ == "__main__":
    raise SystemExit(main())
