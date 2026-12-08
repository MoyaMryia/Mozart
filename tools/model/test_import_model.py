#!/usr/bin/env python3
"""Unit tests for tools/model/import_model.py (pure stdlib, no torch/onnx)."""

from contextlib import redirect_stderr, redirect_stdout
import errno
import io
import json
import os
from pathlib import Path
import stat
import struct
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch
import zipfile

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

import build_dynamic_engines  # noqa: E402
import import_model  # noqa: E402
from realtime_chain_params import derive_geometry  # noqa: E402


def _fake_tensor(shape: tuple[int, ...]) -> SimpleNamespace:
    return SimpleNamespace(shape=shape)


def _valid_checkpoint(
    sample_rate: int = 40000,
    *,
    version: str = "v2",
    f0: object = 1,
    spk_count: int = 109,
    emb_channels: int = 768,
) -> dict:
    config = [
        1025,
        32,
        192,
        192,
        768,
        2,
        6,
        3,
        0,
        "1",
        [3, 7, 11],
        [[1, 3, 5], [1, 3, 5], [1, 3, 5]],
        [10, 10, 2, 2],
        512,
        [16, 16, 4, 4],
        spk_count,
        256,
        sample_rate,
    ]
    return {
        "version": version,
        "f0": f0,
        "config": config,
        "weight": {
            "emb_g.weight": _fake_tensor((spk_count, 256)),
            "enc_p.emb_phone.weight": _fake_tensor((192, emb_channels)),
        },
    }


def _parse_json_lines(text: str) -> list[dict]:
    lines = [line for line in text.splitlines() if line.strip()]
    return [json.loads(line) for line in lines]


def _make_spoofed_zip_bomb(path: Path, real_size: int) -> None:
    """Create a deflated zip whose header lies and claims uncompressed_size=1."""
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.writestr("voice.pth", b"\x00" * real_size)
    raw = bytearray(buf.getvalue())

    lfh = raw.find(b"PK\x03\x04")
    cdh = raw.find(b"PK\x01\x02")
    assert lfh != -1 and cdh != -1
    # Local file header uncompressed size sits at offset +22 (uint32 LE).
    assert struct.unpack_from("<I", raw, lfh + 22)[0] == real_size
    struct.pack_into("<I", raw, lfh + 22, 1)
    # Central directory header uncompressed size sits at offset +24 (uint32 LE).
    assert struct.unpack_from("<I", raw, cdh + 24)[0] == real_size
    struct.pack_into("<I", raw, cdh + 24, 1)
    path.write_bytes(raw)


class ModelIdValidationTest(unittest.TestCase):
    def test_valid_model_ids(self):
        for model_id in ("a", "0", "a-1", "frieren-40k", "a" * 64):
            with self.subTest(model_id=model_id):
                self.assertEqual(import_model.validate_model_id(model_id), model_id)

    def test_invalid_model_ids(self):
        invalid = (
            "",
            "-lead-dash",
            "UpperCase",
            "has space",
            "under_score",
            "角色",
            "../escape",
            "demo-40k\n",
            "demo-40k\r\n",
            "a" * 65,
        )
        for model_id in invalid:
            with self.subTest(model_id=model_id):
                with self.assertRaises(import_model.ValidationError):
                    import_model.validate_model_id(model_id)


class InputPreparationAndZipSafetyTest(unittest.TestCase):
    def test_single_pth_and_optional_index(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pth = root / "voice.pth"
            idx = root / "voice.index"
            pth.write_bytes(b"pth")
            idx.write_bytes(b"idx")

            only_pth = import_model.prepare_inputs(pth, root / "w1")
            self.assertEqual(only_pth.pth_path, pth)
            self.assertIsNone(only_pth.index_path)
            self.assertIsNone(only_pth.sculptor_onnx)
            self.assertIsNone(only_pth.extracted_avatar)

            with_idx = import_model.prepare_inputs(
                pth, root / "w2", explicit_index=idx
            )
            self.assertEqual(with_idx.pth_path, pth)
            self.assertEqual(with_idx.index_path, idx)

    def test_unsupported_source_and_bad_index_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bad_src = root / "voice.onnx"
            bad_src.write_bytes(b"onnx")
            with self.assertRaisesRegex(
                import_model.ValidationError, "unsupported source extension"
            ):
                import_model.prepare_inputs(bad_src, root / "w1")

            pth = root / "voice.pth"
            pth.write_bytes(b"pth")
            bad_idx = root / "voice.txt"
            bad_idx.write_bytes(b"txt")
            with self.assertRaisesRegex(
                import_model.ValidationError, r"\.index extension"
            ):
                import_model.prepare_inputs(
                    pth, root / "w2", explicit_index=bad_idx
                )

    def test_valid_nested_zip_with_macos_junk_sculptor_and_avatar(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            archive = root / "bundle.zip"
            with zipfile.ZipFile(archive, "w") as zf:
                zf.writestr("__MACOSX/._voice.pth", b"junk")
                zf.writestr(".DS_Store", b"junk")
                zf.writestr("MyModel/.DS_Store", b"junk")
                zf.writestr("MyModel/weights/Character.PTH", b"real-pth")
                zf.writestr("MyModel/index/added.index", b"real-idx")
                zf.writestr("MyModel/sculptor.onnx", b"sculptor-onnx")
                zf.writestr(
                    "MyModel/sculptor.json",
                    json.dumps({
                        "gender": 1,
                        "target_f0": 260.0,
                        "target_f0_std": 35.0,
                        "softness": 0.5,
                    }),
                )
                zf.writestr("MyModel/avatar.webp", b"RIFF....WEBP")

            prepared = import_model.prepare_inputs(archive, root / "work")
            self.assertEqual(prepared.pth_path.read_bytes(), b"real-pth")
            self.assertIsNotNone(prepared.index_path)
            self.assertEqual(prepared.index_path.read_bytes(), b"real-idx")
            self.assertIsNotNone(prepared.sculptor_onnx)
            self.assertIsNotNone(prepared.sculptor_json)
            self.assertIsNotNone(prepared.extracted_avatar)
            self.assertEqual(prepared.extracted_avatar.name, "avatar.webp")

    def test_explicit_index_overrides_zip_index(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            archive = root / "bundle.zip"
            explicit = root / "override.index"
            explicit.write_bytes(b"explicit-idx")
            with zipfile.ZipFile(archive, "w") as zf:
                zf.writestr("model.pth", b"pth")
                zf.writestr("a.index", b"idx-a")
                zf.writestr("b.index", b"idx-b")

            prepared = import_model.prepare_inputs(
                archive, root / "work", explicit_index=explicit
            )
            self.assertEqual(prepared.index_path, explicit)

    def test_zip_rejects_traversal_absolute_drive_and_symlink(self):
        bad_entries = (
            ("../evil.pth", "escapes target directory"),
            ("sub/../../evil.pth", "escapes target directory"),
            ("__MACOSX/../../evil.pth", "escapes target directory"),
            ("/etc/passwd", "absolute path"),
            ("\\windows\\evil.pth", "absolute path"),
            ("C:/evil.pth", "drive prefix"),
            ("D:\\evil.pth", "drive prefix"),
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for idx, (entry_name, expected_error) in enumerate(bad_entries):
                with self.subTest(entry=entry_name):
                    archive = root / f"bad_{idx}.zip"
                    with zipfile.ZipFile(archive, "w") as zf:
                        zf.writestr(entry_name, b"evil")
                    with self.assertRaisesRegex(
                        import_model.ValidationError, expected_error
                    ):
                        import_model.safe_extract_zip(archive, root / f"out_{idx}")

            symlink_zip = root / "symlink.zip"
            with zipfile.ZipFile(symlink_zip, "w") as zf:
                info = zipfile.ZipInfo("link.pth")
                info.create_system = 3
                info.external_attr = (stat.S_IFLNK | 0o777) << 16
                zf.writestr(info, "/etc/passwd")
            with self.assertRaisesRegex(
                import_model.ValidationError, "symbolic link"
            ):
                import_model.safe_extract_zip(symlink_zip, root / "out_symlink")

    def test_zip_enforces_file_count_and_streaming_byte_limit(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            # Ignored macOS/dot entries do not count toward max_extract_files.
            archive_ok = root / "within_limit.zip"
            with zipfile.ZipFile(archive_ok, "w") as zf:
                zf.writestr("__MACOSX/._a", b"x")
                zf.writestr(".DS_Store", b"x")
                zf.writestr("a.pth", b"1")
                zf.writestr("b.index", b"2")
            extracted = import_model.safe_extract_zip(
                archive_ok, root / "ok", max_extract_files=2
            )
            self.assertEqual(len(extracted), 2)

            archive_many = root / "too_many.zip"
            with zipfile.ZipFile(archive_many, "w") as zf:
                for i in range(4):
                    zf.writestr(f"f{i}.txt", b"x")
            with self.assertRaisesRegex(
                import_model.ValidationError, "file count exceeds limit"
            ):
                import_model.safe_extract_zip(
                    archive_many, root / "many", max_extract_files=3
                )

            # 1) High-ratio deflated zip exceeding max_extract_bytes.
            high_ratio = root / "high_ratio.zip"
            with zipfile.ZipFile(
                high_ratio, "w", compression=zipfile.ZIP_DEFLATED
            ) as zf:
                zf.writestr("voice.pth", b"\x00" * (64 * 1024))
            self.assertLess(high_ratio.stat().st_size, 512)
            with self.assertRaisesRegex(
                import_model.ValidationError, "extracted size exceeds limit"
            ):
                import_model.safe_extract_zip(
                    high_ratio, root / "high_ratio_out", max_extract_bytes=4096
                )

            # 2) Verify streaming byte counting does not trust ZipInfo.file_size
            #    even when header reports 10 bytes but stream emits 8192 bytes
            #    (mirrors pre-3.14 CPython behavior on spoofed headers).
            tiny_header = root / "tiny_header.zip"
            with zipfile.ZipFile(tiny_header, "w") as zf:
                zf.writestr("voice.pth", b"0123456789")
            with zipfile.ZipFile(tiny_header, "r") as zf:
                self.assertEqual(zf.getinfo("voice.pth").file_size, 10)
            with patch.object(
                zipfile.ZipFile,
                "open",
                return_value=io.BytesIO(b"A" * 8192),
            ):
                with self.assertRaisesRegex(
                    import_model.ValidationError, "extracted size exceeds limit"
                ):
                    import_model.safe_extract_zip(
                        tiny_header, root / "tiny_out", max_extract_bytes=4096
                    )

            # 3) Binary-patched spoofed zip header (file_size=1 vs 64 KiB stream)
            #    must always be rejected as ValidationError across Python versions.
            bomb = root / "bomb.zip"
            _make_spoofed_zip_bomb(bomb, real_size=64 * 1024)
            with zipfile.ZipFile(bomb, "r") as zf:
                self.assertEqual(zf.getinfo("voice.pth").file_size, 1)
            with self.assertRaises(import_model.ValidationError):
                import_model.safe_extract_zip(
                    bomb, root / "bomb_out", max_extract_bytes=4096
                )

    def test_zip_rejects_bad_asset_cardinality_and_partial_sculptor(self):
        cases = (
            ("no_pth", {"readme.txt": b"hi"}, "no .pth"),
            (
                "two_pth",
                {"a.pth": b"1", "b.pth": b"2"},
                "2 .pth files",
            ),
            (
                "two_index",
                {"a.pth": b"1", "1.index": b"x", "2.index": b"y"},
                "2 .index files",
            ),
            (
                "only_sculptor_onnx",
                {"a.pth": b"1", "sculptor.onnx": b"onnx"},
                "must appear as a pair",
            ),
            (
                "only_sculptor_json",
                {"a.pth": b"1", "sculptor.json": b"{}"},
                "must appear as a pair",
            ),
            (
                "broken_sculptor_json",
                {"a.pth": b"1", "sculptor.onnx": b"onnx", "sculptor.json": b"{bad"},
                "invalid sculptor.json",
            ),
            (
                "empty_sculptor_onnx",
                {
                    "a.pth": b"1",
                    "sculptor.onnx": b"",
                    "sculptor.json": json.dumps({
                        "gender": 1,
                        "target_f0": 260.0,
                        "target_f0_std": 35.0,
                        "softness": 0.5,
                    }).encode(),
                },
                "sculptor.onnx must not be empty",
            ),
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for name, files, expected_error in cases:
                with self.subTest(case=name):
                    archive = root / f"{name}.zip"
                    with zipfile.ZipFile(archive, "w") as zf:
                        for entry, payload in files.items():
                            zf.writestr(entry, payload)
                    with self.assertRaisesRegex(
                        import_model.ValidationError, expected_error
                    ):
                        import_model.prepare_inputs(archive, root / f"w_{name}")

    def test_sculptor_json_and_onnx_contract_validation(self):
        valid_json = {
            "gender": -1,
            "target_f0": 140.0,
            "target_f0_std": 0.0,
            "softness": 1.0,
        }
        bad_json_cases = (
            ("missing_gender", {k: v for k, v in valid_json.items() if k != "gender"}, "missing required field 'gender'"),
            ("missing_softness", {k: v for k, v in valid_json.items() if k != "softness"}, "missing required field 'softness'"),
            ("bool_gender", {**valid_json, "gender": True}, "'gender' must be integer"),
            ("zero_gender", {**valid_json, "gender": 0}, "'gender' must be integer"),
            ("zero_f0", {**valid_json, "target_f0": 0.0}, "'target_f0' must be > 0"),
            ("bool_f0", {**valid_json, "target_f0": True}, "'target_f0' must be a number"),
            ("nan_f0", {**valid_json, "target_f0": float("nan")}, "'target_f0' must be finite"),
            ("inf_f0", {**valid_json, "target_f0": float("inf")}, "'target_f0' must be finite"),
            ("neg_std", {**valid_json, "target_f0_std": -0.1}, "'target_f0_std' must be >= 0"),
            ("softness_high", {**valid_json, "softness": 1.1}, "'softness' must be within"),
            ("softness_low", {**valid_json, "softness": -0.01}, "'softness' must be within"),
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            valid_path = root / "valid_sculptor.json"
            valid_path.write_text(json.dumps(valid_json), encoding="utf-8")
            import_model._validate_sculptor_json(valid_path)

            for name, payload, expected_error in bad_json_cases:
                with self.subTest(json_case=name):
                    path = root / f"{name}.json"
                    path.write_text(json.dumps(payload), encoding="utf-8")
                    with self.assertRaisesRegex(
                        import_model.ValidationError, expected_error
                    ):
                        import_model._validate_sculptor_json(path)

        # Validate sculptor.onnx shape contract against realtime geometry.
        front_frames = derive_geometry().front_frames

        def _fake_onnx_model(inputs: dict[str, list[int]]):
            graph_inputs = [
                SimpleNamespace(
                    name=name,
                    type=SimpleNamespace(
                        tensor_type=SimpleNamespace(
                            shape=SimpleNamespace(
                                dim=[SimpleNamespace(dim_value=d) for d in dims]
                            )
                        )
                    ),
                )
                for name, dims in inputs.items()
            ]
            return SimpleNamespace(graph=SimpleNamespace(input=graph_inputs))

        valid_inputs = {
            "hubert_upsampled": [1, front_frames, 768],
            "intent_signals": [1, front_frames, 4],
            "cond": [1, 4],
        }
        fake_onnx = SimpleNamespace(load=lambda _: _fake_onnx_model(valid_inputs))
        with patch.dict(sys.modules, {"onnx": fake_onnx}):
            import_model.validate_sculptor_onnx(
                Path("sculptor.onnx"), front_frames, 768
            )

        bad_onnx_cases = (
            (
                "dynamic_dim",
                {**valid_inputs, "hubert_upsampled": [1, 0, 768]},
                "dynamic dim",
            ),
            (
                "wrong_frames",
                {**valid_inputs, "hubert_upsampled": [1, front_frames - 1, 768]},
                "hubert_upsampled",
            ),
            (
                "wrong_emb",
                {**valid_inputs, "hubert_upsampled": [1, front_frames, 256]},
                "hubert_upsampled",
            ),
            (
                "wrong_intent",
                {**valid_inputs, "intent_signals": [1, front_frames, 3]},
                "intent_signals",
            ),
            (
                "missing_cond",
                {k: v for k, v in valid_inputs.items() if k != "cond"},
                "cond",
            ),
        )
        for name, inputs, expected_error in bad_onnx_cases:
            with self.subTest(onnx_case=name):
                fake_onnx_bad = SimpleNamespace(
                    load=lambda _, inp=inputs: _fake_onnx_model(inp)
                )
                with patch.dict(sys.modules, {"onnx": fake_onnx_bad}):
                    with self.assertRaisesRegex(
                        import_model.ValidationError, expected_error
                    ):
                        import_model.validate_sculptor_onnx(
                            Path("sculptor.onnx"), front_frames, 768
                        )

    def test_zip_unsupported_compression_and_os_error_propagation(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            # 1) Unsupported compression method -> NotImplementedError -> ValidationError.
            unsupported = root / "unsupported.zip"
            with zipfile.ZipFile(unsupported, "w") as zf:
                zf.writestr("voice.pth", b"payload")
            raw = bytearray(unsupported.read_bytes())
            lfh = raw.find(b"PK\x03\x04")
            cdh = raw.find(b"PK\x01\x02")
            struct.pack_into("<H", raw, lfh + 8, 99)
            struct.pack_into("<H", raw, cdh + 10, 99)
            unsupported.write_bytes(raw)
            with self.assertRaisesRegex(
                import_model.ValidationError, "failed to extract zip entry"
            ):
                import_model.safe_extract_zip(unsupported, root / "out_unsup")

            # 2) Disk-full OSError during extraction must NOT be masked as ValidationError;
            #    it propagates to main() as Internal error with exit code 1.
            valid_zip = root / "valid.zip"
            with zipfile.ZipFile(valid_zip, "w") as zf:
                zf.writestr("voice.pth", b"payload")
            real_open = Path.open

            def fail_write(path_self, mode="r", *args, **kwargs):
                if "w" in mode:
                    raise OSError(errno.ENOSPC, "No space left on device")
                return real_open(path_self, mode, *args, **kwargs)

            with patch.object(Path, "open", autospec=True, side_effect=fail_write):
                with self.assertRaises(OSError) as ctx:
                    import_model.safe_extract_zip(valid_zip, root / "out_enospc")
                self.assertEqual(ctx.exception.errno, errno.ENOSPC)

            stdout_buf = io.StringIO()
            with patch.object(Path, "open", autospec=True, side_effect=fail_write), \
                    redirect_stdout(stdout_buf):
                rc = import_model.main([
                    "--source",
                    str(valid_zip),
                    "--model-id",
                    "demo-40k",
                    "--check-only",
                ])
            self.assertEqual(rc, import_model.EXIT_BUILD_ERROR)
            events = _parse_json_lines(stdout_buf.getvalue())
            self.assertEqual(events[-1]["event"], "error")
            self.assertEqual(events[-1]["code"], "Internal")


class CheckpointValidationAndConfigTest(unittest.TestCase):
    def test_valid_v2_f0_sample_rates_and_config_generation(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for sr in (32000, 40000, 48000):
                with self.subTest(sample_rate=sr):
                    info = import_model.validate_checkpoint(
                        _valid_checkpoint(sample_rate=sr, spk_count=109)
                    )
                    self.assertEqual(info.version, "v2")
                    self.assertTrue(info.f0)
                    self.assertEqual(info.sample_rate, sr)
                    self.assertEqual(info.emb_channels, 768)
                    self.assertEqual(info.spk_count, 109)

                    out = root / f"cfg_{sr}"
                    out.mkdir()
                    cfg_path = import_model.write_config_json(out, info)
                    parsed = json.loads(cfg_path.read_text(encoding="utf-8"))
                    self.assertEqual(
                        parsed,
                        {
                            "version": "v2",
                            "f0": True,
                            "data": {"sampling_rate": sr},
                            "model": {"emb_channels": 768},
                            "spk": {"id": 0, "count": 109},
                        },
                    )
                    # Cross-check with build_dynamic_engines.load_model_config.
                    loaded = build_dynamic_engines.load_model_config(cfg_path)
                    self.assertEqual(loaded.sampling_rate, sr)
                    self.assertEqual(loaded.emb_channels, 768)
                    self.assertEqual(loaded.spk_id, 0)
                    self.assertEqual(loaded.spk_count, 109)

    def test_reject_invalid_checkpoints(self):
        cases = (
            ("v1", _valid_checkpoint(version="v1"), "unsupported RVC version"),
            ("no_f0_int", _valid_checkpoint(f0=0), "F0-enabled"),
            ("no_f0_bool", _valid_checkpoint(f0=False), "F0-enabled"),
            ("bad_sr", _valid_checkpoint(sample_rate=44100), "unsupported sampling_rate"),
            ("bad_emb", _valid_checkpoint(emb_channels=256), "unsupported emb_channels"),
            (
                "missing_emb_g",
                {**_valid_checkpoint(), "weight": {}},
                "emb_g.weight",
            ),
            (
                "short_config",
                {**_valid_checkpoint(), "config": [40000]},
                "checkpoint config",
            ),
        )
        for name, ckpt, expected_error in cases:
            with self.subTest(case=name):
                with self.assertRaisesRegex(
                    import_model.ValidationError, expected_error
                ):
                    import_model.validate_checkpoint(ckpt)

    def test_probe_checkpoint_forces_weights_only_true(self):
        calls: list[tuple] = []

        def fake_load(path, **kwargs):
            calls.append((path, kwargs))
            return _valid_checkpoint(sample_rate=48000, spk_count=5)

        fake_torch = SimpleNamespace(load=fake_load)
        with patch.dict(sys.modules, {"torch": fake_torch}):
            info = import_model.probe_checkpoint(Path("dummy.pth"))

        self.assertEqual(info.sample_rate, 48000)
        self.assertEqual(info.spk_count, 5)
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0][1].get("map_location"), "cpu")
        self.assertIs(calls[0][1].get("weights_only"), True)

    def test_export_generator_onnx_load_generator_forces_weights_only_true(self):
        calls: list[dict] = []
        ckpt = _valid_checkpoint(sample_rate=40000, spk_count=3)

        class DummyModule:
            def __init__(self, *args, **kwargs):
                pass

            def eval(self):
                return self

            def float(self):
                return self

            def named_modules(self):
                return []

            def modules(self):
                return []

            def load_state_dict(self, weights, strict=False):
                return SimpleNamespace(missing_keys=[], unexpected_keys=[])

        def fake_load(path, **kwargs):
            calls.append(kwargs)
            return ckpt

        fake_torch = SimpleNamespace(
            load=fake_load,
            nn=SimpleNamespace(
                Module=DummyModule,
                functional=SimpleNamespace(),
            ),
        )
        fake_models = SimpleNamespace(SynthesizerTrnMs768NSFsid=DummyModule)
        fake_infer = SimpleNamespace(module=SimpleNamespace(models=fake_models))
        modules_patch = {
            "torch": fake_torch,
            "torch.nn": fake_torch.nn,
            "torch.nn.functional": fake_torch.nn.functional,
            "infer": fake_infer,
            "infer.module": fake_infer.module,
            "infer.module.models": fake_models,
        }
        # Reload cleanly under mocked torch so host without PyTorch can test it.
        sys.modules.pop("export_generator_onnx", None)
        try:
            with patch.dict(sys.modules, modules_patch), \
                    patch.object(sys, "path", list(sys.path)):
                import export_generator_onnx  # noqa: E402

                _, sr = export_generator_onnx.load_generator(
                    Path("dummy.pth"), Path("/fake/rvc")
                )
            self.assertEqual(sr, 40000)
            self.assertEqual(len(calls), 1)
            self.assertIs(calls[0].get("weights_only"), True)
            self.assertEqual(calls[0].get("map_location"), "cpu")
        finally:
            sys.modules.pop("export_generator_onnx", None)


class EndToEndOrchestrationTest(unittest.TestCase):
    def test_check_only_mode_outputs_summary_and_cleans_auto_workdir(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            archive = root / "voice.zip"
            with zipfile.ZipFile(archive, "w") as zf:
                zf.writestr("voice.pth", b"pth")
                zf.writestr("voice.index", b"idx")
                zf.writestr("avatar.png", b"\x89PNG\r\n\x1a\n")

            stdout_buf = io.StringIO()
            stderr_buf = io.StringIO()
            fake_info = import_model.CheckpointInfo("v2", True, 40000, 768, 109)

            # 1) Auto work-dir is cleaned on exit and extracted_avatar is None (no dangling path).
            created_dirs: list[Path] = []
            real_mkdtemp = tempfile.mkdtemp

            def track_mkdtemp(*args, **kwargs):
                created = Path(real_mkdtemp(*args, **kwargs))
                created_dirs.append(created)
                return str(created)

            with patch.object(
                import_model, "probe_checkpoint", return_value=fake_info
            ), patch.object(
                tempfile, "mkdtemp", side_effect=track_mkdtemp
            ), redirect_stdout(stdout_buf), redirect_stderr(stderr_buf):
                rc = import_model.main([
                    "--source",
                    str(archive),
                    "--model-id",
                    "frieren-40k",
                    "--check-only",
                ])

            self.assertEqual(rc, import_model.EXIT_OK)
            events = _parse_json_lines(stdout_buf.getvalue())
            self.assertEqual([e["event"] for e in events], ["stage", "done"])
            self.assertEqual(events[0]["stage"], "preflight")
            done = events[1]
            self.assertEqual(done["model_id"], "frieren-40k")
            self.assertEqual(done["sample_rate"], 40000)
            self.assertEqual(done["emb_channels"], 768)
            self.assertTrue(done["has_index"])
            self.assertFalse(done["has_sculptor"])
            self.assertIsNone(done["extracted_avatar"])
            self.assertEqual(len(created_dirs), 1)
            self.assertFalse(created_dirs[0].exists())

            # 2) Explicit --work-dir preserves extracted avatar for caller.
            explicit_work = root / "caller-work"
            stdout_buf = io.StringIO()
            with patch.object(
                import_model, "probe_checkpoint", return_value=fake_info
            ), redirect_stdout(stdout_buf), redirect_stderr(stderr_buf):
                rc = import_model.main([
                    "--source",
                    str(archive),
                    "--model-id",
                    "frieren-40k",
                    "--work-dir",
                    str(explicit_work),
                    "--check-only",
                ])
            self.assertEqual(rc, import_model.EXIT_OK)
            done2 = _parse_json_lines(stdout_buf.getvalue())[-1]
            self.assertIsNotNone(done2["extracted_avatar"])
            self.assertTrue(Path(done2["extracted_avatar"]).is_file())

    def test_check_only_validates_sculptor_onnx_before_stopping_services(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            archive = root / "with_sculptor.zip"
            sculptor_params = {
                "gender": 1,
                "target_f0": 260.0,
                "target_f0_std": 35.0,
                "softness": 0.5,
            }
            with zipfile.ZipFile(archive, "w") as zf:
                zf.writestr("voice.pth", b"pth")
                zf.writestr("sculptor.onnx", b"not-a-valid-onnx")
                zf.writestr("sculptor.json", json.dumps(sculptor_params))

            fake_info = import_model.CheckpointInfo("v2", True, 40000, 768, 109)
            front_frames = derive_geometry(output_sample_rate=40000).front_frames

            def _fake_onnx_model(inputs: dict[str, list[int]]):
                graph_inputs = [
                    SimpleNamespace(
                        name=name,
                        type=SimpleNamespace(
                            tensor_type=SimpleNamespace(
                                shape=SimpleNamespace(
                                    dim=[SimpleNamespace(dim_value=d) for d in dims]
                                )
                            )
                        ),
                    )
                    for name, dims in inputs.items()
                ]
                return SimpleNamespace(graph=SimpleNamespace(input=graph_inputs))

            # 1) Corrupt sculptor.onnx fails in --check-only with exit 2 + InvalidArgument and no host path.
            def _corrupt_load(path_str: str):
                raise ValueError(f"failed to parse protobuf at {path_str}")

            stdout_buf = io.StringIO()
            stderr_buf = io.StringIO()
            with patch.object(import_model, "probe_checkpoint", return_value=fake_info), \
                    patch.dict(sys.modules, {"onnx": SimpleNamespace(load=_corrupt_load)}), \
                    redirect_stdout(stdout_buf), redirect_stderr(stderr_buf):
                rc = import_model.main([
                    "--source",
                    str(archive),
                    "--model-id",
                    "bad-sculptor",
                    "--work-dir",
                    str(root / "work-corrupt"),
                    "--check-only",
                ])
            self.assertEqual(rc, import_model.EXIT_INVALID_ARGUMENT)
            err = _parse_json_lines(stdout_buf.getvalue())[-1]
            self.assertEqual(err["event"], "error")
            self.assertEqual(err["code"], "InvalidArgument")
            self.assertIn("sculptor.onnx", err["reason"])
            self.assertNotIn(str(root), err["reason"])
            self.assertNotIn("/", err["reason"])

            # 2) Wrong shape sculptor.onnx fails in --check-only with exit 2 + InvalidArgument.
            bad_inputs = {
                "hubert_upsampled": [1, front_frames - 1, 768],
                "intent_signals": [1, front_frames, 4],
                "cond": [1, 4],
            }
            stdout_buf = io.StringIO()
            with patch.object(import_model, "probe_checkpoint", return_value=fake_info), \
                    patch.dict(
                        sys.modules,
                        {"onnx": SimpleNamespace(load=lambda _: _fake_onnx_model(bad_inputs))},
                    ), \
                    redirect_stdout(stdout_buf):
                rc = import_model.main([
                    "--source",
                    str(archive),
                    "--model-id",
                    "wrong-shape",
                    "--check-only",
                ])
            self.assertEqual(rc, import_model.EXIT_INVALID_ARGUMENT)
            err2 = _parse_json_lines(stdout_buf.getvalue())[-1]
            self.assertEqual(err2["event"], "error")
            self.assertEqual(err2["code"], "InvalidArgument")
            self.assertIn("hubert_upsampled", err2["reason"])

            # 3) Valid sculptor.onnx passes --check-only with has_sculptor=True.
            good_inputs = {
                "hubert_upsampled": [1, front_frames, 768],
                "intent_signals": [1, front_frames, 4],
                "cond": [1, 4],
            }
            stdout_buf = io.StringIO()
            with patch.object(import_model, "probe_checkpoint", return_value=fake_info), \
                    patch.dict(
                        sys.modules,
                        {"onnx": SimpleNamespace(load=lambda _: _fake_onnx_model(good_inputs))},
                    ), \
                    redirect_stdout(stdout_buf):
                rc = import_model.main([
                    "--source",
                    str(archive),
                    "--model-id",
                    "good-sculptor",
                    "--check-only",
                ])
            self.assertEqual(rc, import_model.EXIT_OK)
            done = _parse_json_lines(stdout_buf.getvalue())[-1]
            self.assertEqual(done["event"], "done")
            self.assertTrue(done["has_sculptor"])

    def test_error_reasons_never_leak_host_absolute_paths(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            root_str = str(root)
            pth = root / "voice.pth"
            pth.write_bytes(b"pth")
            corrupt_zip = root / "broken.zip"
            corrupt_zip.write_bytes(b"not-a-zip")
            bad_index_ext = root / "wrong.txt"
            bad_index_ext.write_bytes(b"txt")

            cases: list[tuple[str, list[str], int, str]] = [
                (
                    "missing_source",
                    [
                        "--source",
                        str(root / "missing.pth"),
                        "--model-id",
                        "demo-40k",
                        "--check-only",
                    ],
                    import_model.EXIT_INVALID_ARGUMENT,
                    "InvalidArgument",
                ),
                (
                    "missing_index",
                    [
                        "--source",
                        str(pth),
                        "--index",
                        str(root / "missing.index"),
                        "--model-id",
                        "demo-40k",
                        "--check-only",
                    ],
                    import_model.EXIT_INVALID_ARGUMENT,
                    "InvalidArgument",
                ),
                (
                    "bad_index_ext",
                    [
                        "--source",
                        str(pth),
                        "--index",
                        str(bad_index_ext),
                        "--model-id",
                        "demo-40k",
                        "--check-only",
                    ],
                    import_model.EXIT_INVALID_ARGUMENT,
                    "InvalidArgument",
                ),
                (
                    "corrupt_zip",
                    [
                        "--source",
                        str(corrupt_zip),
                        "--model-id",
                        "demo-40k",
                        "--check-only",
                    ],
                    import_model.EXIT_INVALID_ARGUMENT,
                    "InvalidArgument",
                ),
                (
                    "missing_rvc_source",
                    [
                        "--source",
                        str(pth),
                        "--model-id",
                        "demo-40k",
                        "--output-dir",
                        str(root / "out"),
                        "--rvc-source",
                        str(root / "no-such-rvc"),
                    ],
                    import_model.EXIT_INVALID_ARGUMENT,
                    "InvalidArgument",
                ),
            ]
            for name, argv, expected_rc, expected_code in cases:
                with self.subTest(case=name):
                    stdout_buf = io.StringIO()
                    stderr_buf = io.StringIO()
                    with redirect_stdout(stdout_buf), redirect_stderr(stderr_buf):
                        rc = import_model.main(argv)
                    self.assertEqual(rc, expected_rc)
                    err = _parse_json_lines(stdout_buf.getvalue())[-1]
                    self.assertEqual(err["event"], "error")
                    self.assertEqual(err["code"], expected_code)
                    self.assertNotIn(root_str, err["reason"])
                    self.assertNotRegex(err["reason"], r"(?:^|\s|['\"])/\S+")

            # OSError with filename: stderr keeps full path, stdout JSON only emits strerror.
            valid_zip = root / "valid.zip"
            with zipfile.ZipFile(valid_zip, "w") as zf:
                zf.writestr("voice.pth", b"payload")
            staging_work = root / "staging-work"
            real_open = Path.open

            def fail_write_with_filename(path_self, mode="r", *args, **kwargs):
                if "w" in mode:
                    raise OSError(
                        errno.ENOSPC,
                        "No space left on device",
                        str(path_self),
                    )
                return real_open(path_self, mode, *args, **kwargs)

            stdout_buf = io.StringIO()
            stderr_buf = io.StringIO()
            with patch.object(
                Path, "open", autospec=True, side_effect=fail_write_with_filename
            ), redirect_stdout(stdout_buf), redirect_stderr(stderr_buf):
                rc = import_model.main([
                    "--source",
                    str(valid_zip),
                    "--model-id",
                    "demo-40k",
                    "--work-dir",
                    str(staging_work),
                    "--check-only",
                ])
            self.assertEqual(rc, import_model.EXIT_BUILD_ERROR)
            err = _parse_json_lines(stdout_buf.getvalue())[-1]
            self.assertEqual(err["event"], "error")
            self.assertEqual(err["code"], "Internal")
            self.assertEqual(err["reason"], "No space left on device")
            self.assertNotIn(root_str, err["reason"])
            self.assertIn(str(staging_work), stderr_buf.getvalue())

            # _require_artifact must only expose filename, never full staging path.
            missing_art = root / "out" / "demo-front.engine"
            stderr_buf = io.StringIO()
            with redirect_stderr(stderr_buf):
                with self.assertRaises(import_model.BuildError) as ctx:
                    import_model._require_artifact(missing_art, "realtime front engine")
            self.assertIn("demo-front.engine", ctx.exception.reason)
            self.assertNotIn(root_str, ctx.exception.reason)
            self.assertIn(str(missing_art), stderr_buf.getvalue())

    def test_full_pipeline_orchestration_commands_events_and_artifacts(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rvc_src = root / "RVC"
            rvc_src.mkdir()
            out_dir = root / "staging" / "demo-40k"
            explicit_work = root / "work-demo"
            trtexec_path = root / "trtexec"
            archive = root / "demo.zip"
            sculptor_params = {
                "gender": 1,
                "target_f0": 260.0,
                "target_f0_std": 35.0,
                "softness": 0.5,
            }
            with zipfile.ZipFile(archive, "w") as zf:
                zf.writestr("pack/demo.pth", b"pth")
                zf.writestr("pack/demo.index", b"index-bytes")
                zf.writestr("pack/sculptor.onnx", b"sculptor-onnx-bytes")
                zf.writestr("pack/sculptor.json", json.dumps(sculptor_params))
                zf.writestr("pack/avatar.jpg", b"\xff\xd8\xff")

            subproc_commands: list[list[str]] = []
            validated_roles: list[str] = []
            validated_sculptors: list[tuple[Path, int, int]] = []
            realtime_builds: list[tuple[str, Path, Path, list[str], bool]] = []

            def fake_run_subproc(command, step_name, timeout=1800):
                subproc_commands.append(list(command))
                script_name = Path(command[1]).name
                if script_name == "export_generator_onnx.py":
                    out = Path(command[command.index("--output") + 1])
                    out.write_bytes(b"dynamic-onnx")
                elif script_name == "export_generator_split_onnx.py":
                    front = Path(command[command.index("--front-output") + 1])
                    dec = Path(command[command.index("--decoder-output") + 1])
                    front.write_bytes(b"front-onnx")
                    dec.write_bytes(b"decoder-onnx")
                elif script_name == "build_dynamic_engines.py":
                    eng = Path(command[command.index("--generator-engine") + 1])
                    eng.write_bytes(b"dynamic-engine")
                    # Simulate build_dynamic_engines.py writing engine-side build log and manifest.
                    (eng.parent / f"{eng.stem}-build.log").write_text(
                        "trtexec ok\n", encoding="utf-8"
                    )
                    manifest = Path(command[command.index("--manifest") + 1])
                    manifest.write_text("{}", encoding="utf-8")
                else:
                    raise AssertionError(f"unexpected subprocess: {command}")

            def fake_validate(model_path, role, geom, mel_bands):
                validated_roles.append(role)
                self.assertEqual(geom.output_sample_rate, 40000)

            def fake_validate_sculptor(model_path, front_frames, emb_channels):
                validated_sculptors.append((model_path, front_frames, emb_channels))

            def fake_rt_build(trtexec, model_path, engine_path, extra, log_stream=None):
                realtime_builds.append(
                    (trtexec, model_path, engine_path, list(extra), log_stream is not None)
                )
                engine_path.write_bytes(b"realtime-engine")

            fake_info = import_model.CheckpointInfo("v2", True, 40000, 768, 109)
            stdout_buf = io.StringIO()
            stderr_buf = io.StringIO()

            with patch.dict(os.environ, {"RVC_SOURCE": str(rvc_src)}), \
                    patch.object(import_model, "probe_checkpoint", return_value=fake_info), \
                    patch.object(import_model, "validate_sculptor_onnx", side_effect=fake_validate_sculptor), \
                    patch.object(import_model, "resolve_trtexec", return_value=str(trtexec_path)), \
                    patch.object(import_model, "run_logged_subprocess", side_effect=fake_run_subproc), \
                    patch.object(import_model, "validate_fixed_shapes", side_effect=fake_validate), \
                    patch.object(import_model, "build_realtime_engine", side_effect=fake_rt_build), \
                    redirect_stdout(stdout_buf), redirect_stderr(stderr_buf):
                rc = import_model.main([
                    "--source",
                    str(archive),
                    "--model-id",
                    "demo-40k",
                    "--output-dir",
                    str(out_dir),
                    "--work-dir",
                    str(explicit_work),
                    "--trtexec",
                    str(trtexec_path),
                    "--tier",
                    "balanced",
                ])

            self.assertEqual(rc, import_model.EXIT_OK)

            # 1) Verify stdout is strictly parseable JSON lines in stage order.
            events = _parse_json_lines(stdout_buf.getvalue())
            stage_events = [e for e in events if e["event"] == "stage"]
            stages = [e["stage"] for e in stage_events]
            percents = [e["percent"] for e in stage_events]
            self.assertEqual(
                stages,
                [
                    "preflight",
                    "exporting",
                    "exporting",
                    "compiling_realtime",
                    "compiling_realtime",
                    "compiling_file",
                    "compiling_file",
                ],
            )
            self.assertEqual(percents, sorted(percents))
            self.assertTrue(all(0 <= p <= 100 for p in percents))

            done = events[-1]
            self.assertEqual(done["event"], "done")
            self.assertEqual(done["model_id"], "demo-40k")
            self.assertEqual(done["sample_rate"], 40000)
            self.assertEqual(done["emb_channels"], 768)
            self.assertTrue(done["has_index"])
            self.assertTrue(done["has_sculptor"])
            self.assertIsNotNone(done["extracted_avatar"])
            self.assertTrue(Path(done["extracted_avatar"]).is_file())

            # Sculptor ONNX shape contract checked before export.
            self.assertEqual(len(validated_sculptors), 1)
            self.assertEqual(
                validated_sculptors[0][1:],
                (derive_geometry().front_frames, 768),
            )

            # 2) Verify subprocess commands and flags.
            self.assertEqual(len(subproc_commands), 3)
            dyn_export, split_export, dyn_build = subproc_commands
            self.assertEqual(Path(dyn_export[1]).name, "export_generator_onnx.py")
            self.assertIn("--dynamic-time", dyn_export)
            self.assertEqual(dyn_export[dyn_export.index("--rvc-source") + 1], str(rvc_src))

            self.assertEqual(Path(split_export[1]).name, "export_generator_split_onnx.py")
            self.assertEqual(
                split_export[split_export.index("--front-output") + 1],
                str(out_dir / "demo-40k-front.onnx"),
            )
            self.assertEqual(
                split_export[split_export.index("--decoder-output") + 1],
                str(out_dir / "demo-40k-decoder.onnx"),
            )

            self.assertEqual(Path(dyn_build[1]).name, "build_dynamic_engines.py")
            self.assertIn("--generator-only", dyn_build)
            self.assertEqual(
                dyn_build[dyn_build.index("--generator") + 1],
                str(out_dir / "demo-40k.onnx"),
            )
            self.assertEqual(
                dyn_build[dyn_build.index("--generator-engine") + 1],
                str(out_dir / "demo-40k.engine"),
            )
            self.assertEqual(
                dyn_build[dyn_build.index("--model-config") + 1],
                str(out_dir / "config.json"),
            )
            self.assertEqual(
                dyn_build[dyn_build.index("--model-id") + 1], "demo-40k"
            )
            self.assertEqual(dyn_build[dyn_build.index("--tier") + 1], "balanced")
            self.assertEqual(
                dyn_build[dyn_build.index("--manifest") + 1],
                str(explicit_work / "file-build-manifest.json"),
            )
            self.assertEqual(
                dyn_build[dyn_build.index("--trtexec") + 1], str(trtexec_path)
            )

            # 3) Verify realtime compilation covers ONLY front & decoder (no HuBERT/RMVPE).
            self.assertEqual(validated_roles, ["front", "decoder"])
            self.assertEqual(len(realtime_builds), 2)
            self.assertEqual(realtime_builds[0][2], out_dir / "demo-40k-front.engine")
            self.assertEqual(realtime_builds[1][2], out_dir / "demo-40k-decoder.engine")
            self.assertTrue(all(has_log for *_, has_log in realtime_builds))

            # 4) Verify staging artifacts are clean: no stray build log or manifest in out_dir.
            expected_files = {
                "config.json",
                "demo-40k.onnx",
                "demo-40k.engine",
                "demo-40k-front.onnx",
                "demo-40k-front.engine",
                "demo-40k-decoder.onnx",
                "demo-40k-decoder.engine",
                "demo-40k.index",
                "sculptor.onnx",
                "sculptor.json",
            }
            self.assertEqual({p.name for p in out_dir.iterdir()}, expected_files)
            self.assertTrue((explicit_work / "demo-40k-build.log").is_file())
            self.assertTrue((explicit_work / "file-build-manifest.json").is_file())
            self.assertEqual((out_dir / "demo-40k.index").read_bytes(), b"index-bytes")
            self.assertEqual((out_dir / "sculptor.onnx").read_bytes(), b"sculptor-onnx-bytes")
            loaded_cfg = build_dynamic_engines.load_model_config(out_dir / "config.json")
            self.assertEqual(loaded_cfg.sampling_rate, 40000)

    def test_dynamic_build_failure_extracts_trtexec_log_and_cleans_output_dir(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rvc_src = root / "RVC"
            rvc_src.mkdir()
            pth = root / "voice.pth"
            pth.write_bytes(b"pth")
            out_dir = root / "staging" / "voice-48k"
            fake_info = import_model.CheckpointInfo("v2", True, 48000, 768, 1)

            def fake_run_subproc(command, step_name, timeout=1800):
                script_name = Path(command[1]).name
                if script_name == "export_generator_onnx.py":
                    Path(command[command.index("--output") + 1]).write_bytes(b"onnx")
                elif script_name == "export_generator_split_onnx.py":
                    Path(command[command.index("--front-output") + 1]).write_bytes(b"f")
                    Path(command[command.index("--decoder-output") + 1]).write_bytes(b"d")
                elif script_name == "build_dynamic_engines.py":
                    eng = Path(command[command.index("--generator-engine") + 1])
                    (eng.parent / f"{eng.stem}-build.log").write_text(
                        "[E] TensorRT OOM during tactic selection\n",
                        encoding="utf-8",
                    )
                    raise import_model.BuildError(
                        "offline dynamic engine build failed (exit 1): CalledProcessError"
                    )

            def fake_rt_build(trtexec, model_path, engine_path, extra, log_stream=None):
                engine_path.write_bytes(b"rt")

            stdout_buf = io.StringIO()
            stderr_buf = io.StringIO()
            with patch.object(import_model, "probe_checkpoint", return_value=fake_info), \
                    patch.object(import_model, "resolve_trtexec", return_value="/usr/bin/trtexec"), \
                    patch.object(import_model, "run_logged_subprocess", side_effect=fake_run_subproc), \
                    patch.object(import_model, "validate_fixed_shapes"), \
                    patch.object(import_model, "build_realtime_engine", side_effect=fake_rt_build), \
                    redirect_stdout(stdout_buf), redirect_stderr(stderr_buf):
                rc = import_model.main([
                    "--source",
                    str(pth),
                    "--model-id",
                    "voice-48k",
                    "--output-dir",
                    str(out_dir),
                    "--rvc-source",
                    str(rvc_src),
                ])

            self.assertEqual(rc, import_model.EXIT_BUILD_ERROR)
            events = _parse_json_lines(stdout_buf.getvalue())
            self.assertEqual(events[-1]["event"], "error")
            self.assertEqual(events[-1]["code"], "InferenceFailed")
            self.assertIn("TensorRT OOM during tactic selection", events[-1]["reason"])
            self.assertFalse((out_dir / "voice-48k-build.log").exists())

    def test_error_exit_codes_and_subprocess_stdout_isolation(self):
        # 1) Validation error -> exit 2 + JSON InvalidArgument event.
        stdout_buf = io.StringIO()
        with redirect_stdout(stdout_buf):
            rc = import_model.main([
                "--source",
                "/nonexistent/model.pth",
                "--model-id",
                "BAD_ID",
                "--check-only",
            ])
        self.assertEqual(rc, import_model.EXIT_INVALID_ARGUMENT)
        events = _parse_json_lines(stdout_buf.getvalue())
        self.assertEqual(events[-1]["event"], "error")
        self.assertEqual(events[-1]["code"], "InvalidArgument")

        # 2) Build error -> exit 1 + JSON InferenceFailed event.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rvc_src = root / "RVC"
            rvc_src.mkdir()
            pth = root / "voice.pth"
            pth.write_bytes(b"pth")
            fake_info = import_model.CheckpointInfo("v2", True, 48000, 768, 1)
            stdout_buf = io.StringIO()
            with patch.object(import_model, "probe_checkpoint", return_value=fake_info), \
                    patch.object(import_model, "resolve_trtexec", return_value="/usr/bin/trtexec"), \
                    patch.object(
                        import_model,
                        "run_logged_subprocess",
                        side_effect=import_model.BuildError("export crashed"),
                    ), redirect_stdout(stdout_buf):
                rc = import_model.main([
                    "--source",
                    str(pth),
                    "--model-id",
                    "voice-48k",
                    "--output-dir",
                    str(root / "out"),
                    "--rvc-source",
                    str(rvc_src),
                ])
            self.assertEqual(rc, import_model.EXIT_BUILD_ERROR)
            events = _parse_json_lines(stdout_buf.getvalue())
            self.assertEqual(events[-1]["event"], "error")
            self.assertEqual(events[-1]["code"], "InferenceFailed")
            self.assertIn("export crashed", events[-1]["reason"])

        # 3) Real subprocess stdout is diverted to stderr, never polluting stdout.
        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()
        with redirect_stdout(stdout_buf), redirect_stderr(stderr_buf):
            import_model.run_logged_subprocess(
                [sys.executable, "-c", "print('noisy-stdout')"],
                "noisy-step",
            )
        self.assertEqual(stdout_buf.getvalue(), "")
        self.assertIn("noisy-stdout", stderr_buf.getvalue())

    def test_run_logged_subprocess_timeout_and_exception_cleanup(self):
        # 1) Timeout terminates and reaps the child process.
        with self.assertRaisesRegex(import_model.BuildError, "timed out"):
            import_model.run_logged_subprocess(
                [sys.executable, "-c", "import time; time.sleep(30)"],
                "slow-step",
                timeout=0.15,
            )

        # 2) Unexpected exception while reading stdout terminates and reaps the child.
        spawned: list[subprocess.Popen] = []
        real_popen = subprocess.Popen

        def track_popen(*args, **kwargs):
            proc = real_popen(*args, **kwargs)
            spawned.append(proc)
            return proc

        class FailingStderr:
            def write(self, text):
                raise RuntimeError("stderr write failed")

            def flush(self):
                pass

        with patch.object(subprocess, "Popen", side_effect=track_popen), \
                redirect_stderr(FailingStderr()):
            with self.assertRaisesRegex(RuntimeError, "stderr write failed"):
                import_model.run_logged_subprocess(
                    [
                        sys.executable,
                        "-c",
                        "import time; print('tick', flush=True); time.sleep(30)",
                    ],
                    "interrupted-step",
                    timeout=10,
                )
        self.assertEqual(len(spawned), 1)
        self.assertIsNotNone(spawned[0].poll())

    def test_build_realtime_engines_build_redirects_output_without_polluting_stdout(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_trtexec = root / "fake-trtexec"
            fake_trtexec.write_text(
                f"#!{sys.executable}\n"
                "import pathlib, sys\n"
                "print('trtexec-noisy-stdout', flush=True)\n"
                "print('trtexec-noisy-stderr', file=sys.stderr, flush=True)\n"
                "for arg in sys.argv[1:]:\n"
                "    if arg.startswith('--saveEngine='):\n"
                "        pathlib.Path(arg.split('=', 1)[1]).write_bytes(b'engine')\n",
                encoding="utf-8",
            )
            fake_trtexec.chmod(0o755)
            onnx_path = root / "demo-front.onnx"
            onnx_path.write_bytes(b"onnx")
            engine_path = root / "demo-front.engine"
            log_path = root / "demo-front-build.log"

            # Run in a child interpreter to assert OS fd 1 (stdout) stays completely empty.
            runner = (
                "import pathlib, sys\n"
                f"sys.path.insert(0, {str(SCRIPT_DIR)!r})\n"
                "import build_realtime_engines\n"
                f"with open({str(log_path)!r}, 'w', encoding='utf-8') as f:\n"
                f"    build_realtime_engines.build({str(fake_trtexec)!r}, "
                f"pathlib.Path({str(onnx_path)!r}), "
                f"pathlib.Path({str(engine_path)!r}), ['--fp16'], log_stream=f)\n"
            )
            result = subprocess.run(
                [sys.executable, "-c", runner],
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(result.stdout, "")
            self.assertEqual(result.stderr, "")
            self.assertTrue(engine_path.is_file())
            log_text = log_path.read_text(encoding="utf-8")
            self.assertIn("[realtime-engine]", log_text)
            self.assertIn("trtexec-noisy-stdout", log_text)
            self.assertIn("trtexec-noisy-stderr", log_text)


class AutomaticSculptorProvisioningTest(unittest.TestCase):
    def _run_mocked_import(
        self,
        argv: list[str],
        *,
        rvc_src: Path,
        validate_sculptor_side_effect=None,
    ) -> tuple[int, list[dict], str]:
        fake_info = import_model.CheckpointInfo("v2", True, 40000, 768, 1)

        def fake_run_subproc(command, step_name, timeout=1800):
            script_name = Path(command[1]).name
            if script_name == "export_generator_onnx.py":
                Path(command[command.index("--output") + 1]).write_bytes(b"dyn-onnx")
            elif script_name == "export_generator_split_onnx.py":
                Path(command[command.index("--front-output") + 1]).write_bytes(b"front-onnx")
                Path(command[command.index("--decoder-output") + 1]).write_bytes(b"dec-onnx")
            elif script_name == "build_dynamic_engines.py":
                Path(command[command.index("--generator-engine") + 1]).write_bytes(b"dyn-eng")
            else:
                raise AssertionError(f"unexpected subprocess: {command}")

        def fake_rt_build(trtexec, model_path, engine_path, extra, log_stream=None):
            engine_path.write_bytes(b"rt-eng")

        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()
        with patch.dict(os.environ, {"RVC_SOURCE": str(rvc_src)}), \
                patch.object(import_model, "probe_checkpoint", return_value=fake_info), \
                patch.object(
                    import_model,
                    "validate_sculptor_onnx",
                    side_effect=validate_sculptor_side_effect,
                ), \
                patch.object(import_model, "resolve_trtexec", return_value="/usr/bin/trtexec"), \
                patch.object(import_model, "run_logged_subprocess", side_effect=fake_run_subproc), \
                patch.object(import_model, "validate_fixed_shapes"), \
                patch.object(import_model, "build_realtime_engine", side_effect=fake_rt_build), \
                redirect_stdout(stdout_buf), redirect_stderr(stderr_buf):
            rc = import_model.main(argv)
        return rc, _parse_json_lines(stdout_buf.getvalue()), stderr_buf.getvalue()

    def test_bundled_sculptor_pair_preserved_over_cli_override_and_voice_hint(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rvc_src = root / "RVC"
            rvc_src.mkdir()
            models_dir = root / "models"
            shared = models_dir / "_shared"
            shared.mkdir(parents=True)
            (shared / "sculptor.onnx").write_bytes(b"shared-onnx")
            (shared / "sculptor.engine").write_bytes(b"shared-engine")

            bundled_json = {
                "gender": 1,
                "target_f0": 255.0,
                "target_f0_std": 2.9,
                "softness": 0.62,
            }
            archive = root / "bundled.zip"
            with zipfile.ZipFile(archive, "w") as zf:
                zf.writestr("voice.pth", b"pth")
                zf.writestr("sculptor.onnx", b"bundled-onnx")
                zf.writestr("sculptor.json", json.dumps(bundled_json))

            out_dir = models_dir / "bundled-voice"
            rc, events, _ = self._run_mocked_import(
                [
                    "--source",
                    str(archive),
                    "--model-id",
                    "bundled-voice",
                    "--output-dir",
                    str(out_dir),
                    "--sculptor-json-data",
                    json.dumps({
                        "gender": -1,
                        "target_f0": 120.0,
                        "target_f0_std": 2.0,
                        "softness": 0.25,
                    }),
                    "--voice-hint",
                    "male",
                ],
                rvc_src=rvc_src,
            )
            self.assertEqual(rc, import_model.EXIT_OK)
            done = events[-1]
            self.assertTrue(done["has_sculptor"])
            self.assertTrue(done["has_sculptor_json"])
            self.assertFalse((out_dir / "sculptor.onnx").is_symlink())
            self.assertEqual((out_dir / "sculptor.onnx").read_bytes(), b"bundled-onnx")
            self.assertEqual(
                json.loads((out_dir / "sculptor.json").read_text(encoding="utf-8")),
                bundled_json,
            )
            self.assertFalse((out_dir / "sculptor.engine").exists())

    def test_sculptor_json_data_links_shared_precedence_and_survives_staging_rename(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rvc_src = root / "RVC"
            rvc_src.mkdir()
            pth = root / "voice.pth"
            pth.write_bytes(b"pth")

            models_dir = root / "models"
            shared_dir = models_dir / "_shared"
            sibling_dir = models_dir / "aaa-sibling"
            shared_dir.mkdir(parents=True)
            sibling_dir.mkdir(parents=True)
            (shared_dir / "sculptor.onnx").write_bytes(b"shared-onnx")
            (shared_dir / "sculptor.engine").write_bytes(b"shared-engine")
            (sibling_dir / "sculptor.onnx").write_bytes(b"sibling-onnx")
            (sibling_dir / "sculptor.engine").write_bytes(b"sibling-engine")

            # Simulate daemon staging dir renamed to models_dir/<model_id> on publish.
            staging_out = models_dir / ".import-staging" / "job-1" / "out"
            final_dir = models_dir / "auto-voice"
            params = {
                "gender": 1,
                "target_f0": 244.0,
                "target_f0_std": 3.0,
                "softness": 0.68,
            }
            rc, events, _ = self._run_mocked_import(
                [
                    "--source",
                    str(pth),
                    "--model-id",
                    "auto-voice",
                    "--output-dir",
                    str(staging_out),
                    "--shared-sculptor-dir",
                    str(models_dir),
                    "--final-dir",
                    str(final_dir),
                    "--sculptor-json-data",
                    json.dumps(params),
                    "--voice-hint",
                    "male",
                ],
                rvc_src=rvc_src,
            )
            self.assertEqual(rc, import_model.EXIT_OK)
            done = events[-1]
            self.assertTrue(done["has_sculptor"])
            self.assertTrue(done["has_sculptor_json"])
            self.assertEqual(
                json.loads((staging_out / "sculptor.json").read_text(encoding="utf-8")),
                params,
            )
            self.assertTrue((staging_out / "sculptor.onnx").is_symlink())
            self.assertTrue((staging_out / "sculptor.engine").is_symlink())
            self.assertEqual(
                os.readlink(staging_out / "sculptor.onnx"),
                "../_shared/sculptor.onnx",
            )
            self.assertEqual(
                os.readlink(staging_out / "sculptor.engine"),
                "../_shared/sculptor.engine",
            )

            # Atomic rename to final_dir makes both relative symlinks resolve cleanly.
            staging_out.rename(final_dir)
            self.assertEqual((final_dir / "sculptor.onnx").read_bytes(), b"shared-onnx")
            self.assertEqual((final_dir / "sculptor.engine").read_bytes(), b"shared-engine")

    def test_voice_hint_presets_cover_all_four_variants_and_skip_symlink_donors(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rvc_src = root / "RVC"
            rvc_src.mkdir()
            pth = root / "voice.pth"
            pth.write_bytes(b"pth")

            models_dir = root / "models"
            real_donor = models_dir / "zzz-real"
            link_donor = models_dir / "aaa-symlinked"
            real_donor.mkdir(parents=True)
            link_donor.mkdir(parents=True)
            (real_donor / "sculptor.onnx").write_bytes(b"real-donor-onnx")
            os.symlink("../zzz-real/sculptor.onnx", link_donor / "sculptor.onnx")

            for hint, expected in import_model.VOICE_HINT_SCULPTOR_DEFAULTS.items():
                with self.subTest(voice_hint=hint):
                    out_dir = models_dir / f"voice-{hint}"
                    rc, events, _ = self._run_mocked_import(
                        [
                            "--source",
                            str(pth),
                            "--model-id",
                            f"voice-{hint}",
                            "--output-dir",
                            str(out_dir),
                            "--voice-hint",
                            hint,
                        ],
                        rvc_src=rvc_src,
                    )
                    self.assertEqual(rc, import_model.EXIT_OK)
                    done = events[-1]
                    self.assertTrue(done["has_sculptor"])
                    self.assertTrue(done["has_sculptor_json"])
                    self.assertEqual(
                        json.loads((out_dir / "sculptor.json").read_text(encoding="utf-8")),
                        expected,
                    )
                    # Symlinked donor aaa-symlinked must be skipped in favor of real zzz-real.
                    self.assertEqual(
                        os.readlink(out_dir / "sculptor.onnx"),
                        "../zzz-real/sculptor.onnx",
                    )
                    self.assertFalse((out_dir / "sculptor.engine").exists())

    def test_incompatible_donors_skipped_safely_while_keeping_sculptor_json(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rvc_src = root / "RVC"
            rvc_src.mkdir()
            pth = root / "voice.pth"
            pth.write_bytes(b"pth")

            models_dir = root / "models"
            bad_donor = models_dir / "a-bad"
            good_donor = models_dir / "b-good"
            bad_donor.mkdir(parents=True)
            good_donor.mkdir(parents=True)
            (bad_donor / "sculptor.onnx").write_bytes(b"bad-onnx")
            (good_donor / "sculptor.onnx").write_bytes(b"good-onnx")
            (good_donor / "sculptor.engine").write_bytes(b"good-engine")

            # 1) First donor incompatible -> skip and link second compatible donor.
            def reject_bad(model_path: Path, front_frames: int, emb_channels: int):
                if model_path.parent.name == "a-bad":
                    raise import_model.ValidationError("shape mismatch")

            out_skip = models_dir / "voice-skip"
            rc, events, stderr_text = self._run_mocked_import(
                [
                    "--source",
                    str(pth),
                    "--model-id",
                    "voice-skip",
                    "--output-dir",
                    str(out_skip),
                    "--voice-hint",
                    "female",
                ],
                rvc_src=rvc_src,
                validate_sculptor_side_effect=reject_bad,
            )
            self.assertEqual(rc, import_model.EXIT_OK)
            self.assertTrue(events[-1]["has_sculptor"])
            self.assertEqual(os.readlink(out_skip / "sculptor.onnx"), "../b-good/sculptor.onnx")
            self.assertEqual(os.readlink(out_skip / "sculptor.engine"), "../b-good/sculptor.engine")
            self.assertIn("skipping incompatible donor", stderr_text)

            # 2) All donors incompatible -> import still succeeds with sculptor.json only.
            def reject_all(model_path: Path, front_frames: int, emb_channels: int):
                raise import_model.ValidationError("incompatible shape")

            out_none = models_dir / "voice-json-only"
            rc2, events2, _ = self._run_mocked_import(
                [
                    "--source",
                    str(pth),
                    "--model-id",
                    "voice-json-only",
                    "--output-dir",
                    str(out_none),
                    "--voice-hint",
                    "neutral",
                ],
                rvc_src=rvc_src,
                validate_sculptor_side_effect=reject_all,
            )
            self.assertEqual(rc2, import_model.EXIT_OK)
            self.assertFalse(events2[-1]["has_sculptor"])
            self.assertTrue(events2[-1]["has_sculptor_json"])
            self.assertTrue((out_none / "sculptor.json").is_file())
            self.assertFalse((out_none / "sculptor.onnx").exists())
            self.assertFalse((out_none / "sculptor.onnx").is_symlink())

    def test_bare_pth_without_sculptor_or_voice_hint_does_not_fabricate_sculptor(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rvc_src = root / "RVC"
            rvc_src.mkdir()
            pth = root / "voice.pth"
            pth.write_bytes(b"pth")

            models_dir = root / "models"
            shared = models_dir / "_shared"
            shared.mkdir(parents=True)
            (shared / "sculptor.onnx").write_bytes(b"shared-onnx")

            out_dir = models_dir / "bare-voice"
            rc, events, _ = self._run_mocked_import(
                [
                    "--source",
                    str(pth),
                    "--model-id",
                    "bare-voice",
                    "--output-dir",
                    str(out_dir),
                ],
                rvc_src=rvc_src,
            )
            self.assertEqual(rc, import_model.EXIT_OK)
            self.assertFalse(events[-1]["has_sculptor"])
            self.assertFalse(events[-1]["has_sculptor_json"])
            self.assertFalse((out_dir / "sculptor.json").exists())
            self.assertFalse((out_dir / "sculptor.onnx").exists())
            self.assertFalse((out_dir / "sculptor.onnx").is_symlink())

    def test_invalid_sculptor_json_data_rejected_before_build(self):
        bad_payloads = (
            "{not-json",
            "[]",
            json.dumps({
                "gender": True,
                "target_f0": 230.0,
                "target_f0_std": 2.6,
                "softness": 0.7,
            }),
            json.dumps({
                "gender": 0,
                "target_f0": 230.0,
                "target_f0_std": 2.6,
                "softness": 0.7,
            }),
            json.dumps({
                "gender": 1,
                "target_f0": 0.0,
                "target_f0_std": 2.6,
                "softness": 0.7,
            }),
            json.dumps({
                "gender": 1,
                "target_f0": 230.0,
                "target_f0_std": -0.1,
                "softness": 0.7,
            }),
            json.dumps({
                "gender": 1,
                "target_f0": 230.0,
                "target_f0_std": 2.6,
                "softness": 1.2,
            }),
            json.dumps({
                "gender": 1,
                "target_f0": 230.0,
                "target_f0_std": 2.6,
                "softness": 0.7,
                "extra": 1,
            }),
        )
        with tempfile.TemporaryDirectory() as tmp:
            pth = Path(tmp) / "voice.pth"
            pth.write_bytes(b"pth")
            for raw in bad_payloads:
                with self.subTest(raw=raw):
                    stdout_buf = io.StringIO()
                    with redirect_stdout(stdout_buf):
                        rc = import_model.main([
                            "--source",
                            str(pth),
                            "--model-id",
                            "bad-sculptor",
                            "--sculptor-json-data",
                            raw,
                            "--check-only",
                        ])
                    self.assertEqual(rc, import_model.EXIT_INVALID_ARGUMENT)
                    err = _parse_json_lines(stdout_buf.getvalue())[-1]
                    self.assertEqual(err["event"], "error")
                    self.assertEqual(err["code"], "InvalidArgument")


if __name__ == "__main__":
    unittest.main()
