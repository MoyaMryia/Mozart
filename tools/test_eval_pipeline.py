#!/usr/bin/env python3
"""Unit and edge-case tests for tools/eval_pipeline.py and companion evaluation tools."""

from __future__ import annotations

import ast
from datetime import datetime, timezone
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import patch

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

import eval_pipeline  # noqa: E402


SAMPLE_MOZART_TOML = """# Mozart config
[daemon]
run_dir = "/home/user/mozart-runtime/run"
rpc_timeout_ms = 15000

[pre]
capture_device = "plughw:CARD=MIC,DEV=0"
playback_device = "plughw:CARD=Device,DEV=0"
capture_gain_db = -7.0

[[models]]
id = "demo-voice"
type = "rvc"
path = "/home/user/models/demo"

[bridge]
llama_model_id = "hy-mt3-1.8b"

[[bridge.models]]
id = "hy-mt3-1.8b"
path = "/home/user/models/llm.gguf"
"""


def _write_subtitles(path: Path, rows: list[dict | str]) -> None:
    lines = [r if isinstance(r, str) else json.dumps(r, ensure_ascii=False) for r in rows]
    path.write_text("\n".join(lines) + ("\n" if lines else ""), encoding="utf-8")


def _sample_case(
    *,
    case_id: str = "case_01",
    language: str = "zh",
    target_language: str = "en",
    reference_text: str = "你好世界",
) -> dict:
    return {
        "id": case_id,
        "category": "normal",
        "language": language,
        "target_language": target_language,
        "reference_text": reference_text,
        "expected_segments": [{"index": 0, "text": reference_text}],
        "expected_segment_count": 1,
        "condition": "clean",
        "interference_type": "none",
    }


class TestVramStressAndToml(unittest.TestCase):
    def test_patch_stress_toml_section_aware_with_bridge(self) -> None:
        patched = eval_pipeline.patch_stress_toml(
            SAMPLE_MOZART_TOML,
            run_dir="/tmp/stress/run",
            sub_path="/tmp/stress/subtitles.jsonl",
            cap_sub=4,
            pb_sub=5,
        )
        parsed = tomllib.loads(patched)
        self.assertEqual(parsed["daemon"]["run_dir"], "/tmp/stress/run")
        self.assertEqual(parsed["pre"]["capture_device"], "plughw:CARD=Loopback,DEV=1,SUBDEV=4")
        self.assertEqual(parsed["pre"]["playback_device"], "plughw:CARD=Loopback,DEV=0,SUBDEV=5")
        self.assertEqual(parsed["bridge"]["subtitles_path"], "/tmp/stress/subtitles.jsonl")
        self.assertEqual(parsed["bridge"]["llama_model_id"], "hy-mt3-1.8b")
        self.assertEqual(parsed["models"], [{"id": "demo-voice", "type": "rvc", "path": "/home/user/models/demo"}])

    def test_patch_stress_toml_appends_missing_bridge_without_leaking_into_models(self) -> None:
        no_bridge_toml = """[daemon]
run_dir = "/old/run"

[pre]
capture_device = "old_cap"

[[models]]
id = "demo"
run_dir = "must_not_change"
"""
        patched = eval_pipeline.patch_stress_toml(
            no_bridge_toml,
            run_dir="/new/run",
            sub_path="/new/sub.jsonl",
            cap_sub=2,
            pb_sub=3,
        )
        parsed = tomllib.loads(patched)
        self.assertEqual(parsed["daemon"]["run_dir"], "/new/run")
        self.assertEqual(parsed["pre"]["capture_device"], "plughw:CARD=Loopback,DEV=1,SUBDEV=2")
        self.assertEqual(parsed["pre"]["playback_device"], "plughw:CARD=Loopback,DEV=0,SUBDEV=3")
        self.assertEqual(parsed["bridge"]["subtitles_path"], "/new/sub.jsonl")
        self.assertEqual(parsed["models"][0]["run_dir"], "must_not_change")

    def test_build_vram_stress_script_uses_mode_and_valid_bash(self) -> None:
        patched = eval_pipeline.patch_stress_toml(
            SAMPLE_MOZART_TOML,
            run_dir="/tmp/rw/vram_stress/run",
            sub_path="/tmp/rw/vram_stress/subtitles.jsonl",
            cap_sub=4,
            pb_sub=5,
        )
        script = eval_pipeline.build_vram_stress_remote_script(
            "~/mozart-runtime", "~/mozart-assets", "/tmp/rw", patched
        )
        self.assertIn('mode "$mode"', script)
        self.assertNotIn('route "$mode"', script)
        self.assertNotIn('mode "$mode" || true', script)
        self.assertNotIn("status --json > \"$STEP_SNAP\" || true", script)
        self.assertIn("st_step_${step_idx}_${mode}.json", script)
        proc = subprocess.run(["bash", "-n"], input=script, text=True, capture_output=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_verify_vram_stress_steps_pass_and_fail(self) -> None:
        def make_status(mode: str, *, applied: str | None = None, phase: str = "applied", rvc_state: str | None = None, rvc_model_id: str | None = None, tts_loaded: bool | None = None) -> dict:
            if rvc_state is None:
                rvc_state = "streaming" if mode == "rvc" else "idle"
            if rvc_model_id is None and mode == "rvc":
                rvc_model_id = "dio-brando-v2-40k"
            if tts_loaded is None:
                tts_loaded = mode == "broadcast"
            return {
                "services_active": True,
                "output_mode": {"applied": applied or mode, "phase": phase, "last_error": None},
                "rvc": {"state": rvc_state, "model_id": rvc_model_id},
                "tts": {"model_loaded": tts_loaded},
                "mem_available_mib": 1200.0 if mode != "rvc" else 900.0,
                "swap_mib": 250.0 if mode != "rvc" else 700.0,
                "processes": {"rvc": {"restarts": 0}, "asr": {"restarts": 0}},
            }

        ok_records = [
            (idx, m, make_status(m))
            for idx, m in enumerate(eval_pipeline.VRAM_STRESS_MODES, 1)
        ]
        res_ok = eval_pipeline.verify_vram_stress_steps(ok_records)
        self.assertTrue(res_ok["passed"])
        self.assertEqual(res_ok["step_count"], 6)
        self.assertTrue(all(s["services_active"] is True and s["restarts_total"] == 0 for s in res_ok["steps"]))
        self.assertEqual(res_ok["steps"][0]["rvc_state"], "idle")
        self.assertIs(res_ok["steps"][0]["tts_model_loaded"], False)
        self.assertEqual(res_ok["steps"][1]["rvc_state"], "streaming")
        self.assertEqual(res_ok["steps"][1]["rvc_model_id"], "dio-brando-v2-40k")
        self.assertIs(res_ok["steps"][2]["tts_model_loaded"], True)
        self.assertEqual(res_ok["steps"][1]["mem_available_mib"], 900.0)
        self.assertEqual(res_ok["steps"][1]["swap_mib"], 700.0)

        bad_records = list(ok_records)
        bad_records[2] = (
            3,
            "broadcast",
            make_status("broadcast", applied="rvc", phase="opening_speech"),
        )
        res_bad = eval_pipeline.verify_vram_stress_steps(bad_records)
        self.assertFalse(res_bad["passed"])
        self.assertFalse(res_bad["steps"][2]["passed"])

        # Fails when rvc stays streaming off-rvc or tts remains loaded off-broadcast
        leaked_rvc = list(ok_records)
        leaked_rvc[3] = (
            4,
            "direct",
            make_status("direct", rvc_state="streaming", rvc_model_id="dio-brando-v2-40k"),
        )
        res_leaked_rvc = eval_pipeline.verify_vram_stress_steps(leaked_rvc)
        self.assertFalse(res_leaked_rvc["passed"])
        self.assertFalse(res_leaked_rvc["steps"][3]["passed"])

        leaked_tts = list(ok_records)
        leaked_tts[4] = (
            5,
            "rvc",
            make_status("rvc", tts_loaded=True),
        )
        res_leaked_tts = eval_pipeline.verify_vram_stress_steps(leaked_tts)
        self.assertFalse(res_leaked_tts["passed"])
        self.assertFalse(res_leaked_tts["steps"][4]["passed"])

    def test_verify_vram_stress_steps_fails_on_restarts_inactive_or_incomplete(self) -> None:
        def make_ok(idx: int, mode: str) -> tuple[int, str, dict]:
            return (
                idx,
                mode,
                {
                    "services_active": True,
                    "output_mode": {"applied": mode, "phase": "applied", "last_error": None},
                    "rvc": {
                        "state": "streaming" if mode == "rvc" else "idle",
                        "model_id": "dio-brando-v2-40k" if mode == "rvc" else None,
                    },
                    "tts": {"model_loaded": mode == "broadcast"},
                    "processes": {"rvc": {"restarts": 0}},
                },
            )

        restarted = [make_ok(i, m) for i, m in enumerate(eval_pipeline.VRAM_STRESS_MODES, 1)]
        restarted[1] = (
            2,
            "rvc",
            {
                "services_active": True,
                "output_mode": {"applied": "rvc", "phase": "applied", "last_error": None},
                "rvc": {"state": "streaming", "model_id": "dio-brando-v2-40k"},
                "tts": {"model_loaded": False},
                "processes": {"rvc": {"restarts": 3}},
            },
        )
        res_restart = eval_pipeline.verify_vram_stress_steps(restarted)
        self.assertFalse(res_restart["passed"])
        self.assertFalse(res_restart["steps"][1]["passed"])
        self.assertEqual(res_restart["steps"][1]["restarts_total"], 3)

        inactive = [make_ok(i, m) for i, m in enumerate(eval_pipeline.VRAM_STRESS_MODES, 1)]
        inactive[0] = (
            1,
            "direct",
            {
                "services_active": False,
                "output_mode": {"applied": "direct", "phase": "applied", "last_error": None},
                "rvc": {"state": "idle", "model_id": None},
                "tts": {"model_loaded": False},
                "processes": {"rvc": {"restarts": 0}},
            },
        )
        res_inactive = eval_pipeline.verify_vram_stress_steps(inactive)
        self.assertFalse(res_inactive["passed"])
        self.assertFalse(res_inactive["steps"][0]["passed"])
        self.assertFalse(res_inactive["steps"][0]["services_active"])

        partial = [make_ok(i, m) for i, m in enumerate(eval_pipeline.VRAM_STRESS_MODES[:5], 1)]
        res_partial = eval_pipeline.verify_vram_stress_steps(partial)
        self.assertFalse(res_partial["passed"])
        self.assertEqual(res_partial["step_count"], 5)

        wrong_order = [make_ok(i, m) for i, m in enumerate(reversed(eval_pipeline.VRAM_STRESS_MODES), 1)]
        res_order = eval_pipeline.verify_vram_stress_steps(wrong_order)
        self.assertFalse(res_order["passed"])


class TestMetricsAndReporting(unittest.TestCase):
    def test_qc_pass_rate_none_on_zero_finals(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sub = Path(td) / "subtitles.jsonl"
            _write_subtitles(sub, [])
            st_start = {"asr": {"finals": 5}, "bridge": {"qc_rejected": 1, "translate_failed": 0}}
            st_final = {"asr": {"finals": 5}, "bridge": {"qc_rejected": 1, "translate_failed": 0}}
            cm = eval_pipeline.evaluate_case_metrics(_sample_case(), sub, st_start, st_final)
            self.assertIsNone(cm["translation_qc"]["qc_pass_rate"])

            cm_nost = eval_pipeline.evaluate_case_metrics(_sample_case(), sub, None, None)
            self.assertIsNone(cm_nost["translation_qc"]["qc_pass_rate"])

    def test_qc_pass_rate_accounts_for_failed_mt_without_qc_reject(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sub = Path(td) / "subtitles.jsonl"
            _write_subtitles(
                sub,
                [
                    {
                        "seq": 1,
                        "utterance_id": "u1:1",
                        "zh": "测试",
                        "en": "",
                        "final": True,
                        "revision": 1,
                        "translation_status": "failed",
                    }
                ],
            )
            st_final = {"asr": {"finals": 1}, "bridge": {"qc_rejected": 0, "translate_failed": 1, "translated": 0}}
            cm = eval_pipeline.evaluate_case_metrics(
                _sample_case(), sub, None, st_final, isolated_counters=True
            )
            self.assertEqual(cm["translation_qc"]["failed"], 1)
            self.assertEqual(cm["translation_qc"]["qc_pass_rate"], 0.0)

    def test_en_to_zh_echo_and_mismatch_detection(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sub = Path(td) / "subtitles.jsonl"
            _write_subtitles(
                sub,
                [
                    {
                        "seq": 1,
                        "utterance_id": "u1:1",
                        "zh": "Hello world.",
                        "en": "Hello world.",
                        "final": True,
                        "revision": 2,
                        "translation_status": "completed",
                        "translate_ms": 0,
                    },
                    {
                        "seq": 2,
                        "utterance_id": "u1:2",
                        "zh": "你好。",
                        "en": "Hello there.",
                        "final": True,
                        "revision": 2,
                        "translation_status": "completed",
                        "translate_ms": 220,
                    },
                    {
                        "seq": 3,
                        "utterance_id": "u1:3",
                        "zh": "Good morning.",
                        "en": "早上好。",
                        "final": True,
                        "revision": 2,
                        "translation_status": "completed",
                        "translate_ms": 310,
                    },
                ],
            )
            case = _sample_case(language="en", target_language="zh", reference_text="Hello world.")
            cm = eval_pipeline.evaluate_case_metrics(case, sub, None, None)
            self.assertEqual(cm["translation_qc"]["echoed_mt"], 1)
            self.assertEqual(cm["translation_qc"]["target_mismatch_count"], 2)

    def test_mixed_language_segment_joining_preserves_ascii_boundaries(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            sub = Path(td) / "subtitles.jsonl"
            _write_subtitles(
                sub,
                [
                    {
                        "seq": 1,
                        "utterance_id": "u1:1",
                        "zh": "hello",
                        "online_text": "hello",
                        "en": "你好",
                        "final": True,
                        "revision": 1,
                        "translation_status": "completed",
                        "translate_ms": 120,
                    },
                    {
                        "seq": 2,
                        "utterance_id": "u1:2",
                        "zh": "world",
                        "online_text": "world",
                        "en": "世界",
                        "final": True,
                        "revision": 1,
                        "translation_status": "completed",
                        "translate_ms": 130,
                    },
                ],
            )
            case = _sample_case(language="mixed", target_language="en", reference_text="hello world")
            cm = eval_pipeline.evaluate_case_metrics(case, sub, None, None)
            self.assertEqual(cm["hypothesis_text"], "hello world")
            self.assertEqual(cm["online_hypothesis_text"], "hello world")
            self.assertEqual(cm["asr_accuracy"]["rate"], 0.0)


class TestHelpersAndOfflineRecompute(unittest.TestCase):
    def test_utc_compact_ts_uses_utc_timezone(self) -> None:
        fixed_utc = datetime(2026, 12, 6, 14, 5, 9, tzinfo=timezone.utc)
        with patch("eval_pipeline.datetime") as mock_dt:
            mock_dt.now.return_value = fixed_utc
            ts = eval_pipeline.utc_compact_ts()
            mock_dt.now.assert_called_once_with(timezone.utc)
            self.assertEqual(ts, "20261206-140509")

    def test_resolve_manifest_cases_inherits_base_case_id(self) -> None:
        manifest = json.loads(eval_pipeline.DEFAULT_MANIFEST.read_text(encoding="utf-8"))
        resolved = {c["id"]: c for c in eval_pipeline.resolve_manifest_cases(manifest)}
        self.assertIn("chunks", resolved["pert_dropout_zh_01"])
        self.assertEqual(resolved["pert_dropout_zh_01"]["chunks"], resolved["ext_midpause_01"]["chunks"])

    def test_parse_latest_subtitle_records_malformed_and_revisions(self) -> None:
        raw = "\n".join(
            [
                "{bad json",
                json.dumps({"utterance_id": "", "final": True}),
                json.dumps({"utterance_id": "a:1", "final": False, "revision": 0, "zh": "partial"}),
                json.dumps({"utterance_id": "a:1", "final": True, "revision": 1, "zh": "first"}),
                json.dumps({"utterance_id": "a:1", "final": True, "revision": None, "zh": "refined"}),
            ]
        )
        recs, malformed = eval_pipeline.parse_latest_subtitle_records(raw)
        self.assertEqual(malformed, 1)
        self.assertEqual(len(recs), 1)
        self.assertEqual(recs[0]["first_final"]["zh"], "first")
        self.assertEqual(recs[0]["latest"]["zh"], "refined")

    def test_recompute_run_dir_offline(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            run_dir = Path(td)
            (run_dir / "logs").mkdir()
            (run_dir / "logs" / "mozart.toml").write_text("[bridge]\nllama_model_id = \"hy-mt3\"\n", encoding="utf-8")
            c1 = _sample_case(case_id="c_zero", language="zh", target_language="en", reference_text="测试")
            c2 = _sample_case(case_id="c_echo", language="en", target_language="zh", reference_text="Hello")
            snapshot = {
                "started_utc": "2026-12-06T12:00:00Z",
                "mode": "acoustic",
                "phase": "phase1-acoustic",
                "iter": "test_recompute",
                "tag": "clean",
                "target": "jetson",
                "git_sha": "deadbeef",
                "selected_case_ids": ["c_zero", "c_echo"],
                "manifest": {"cases": [c1, c2]},
            }
            (run_dir / "manifest_snapshot.json").write_text(json.dumps(snapshot), encoding="utf-8")
            (run_dir / "cases" / "c_zero").mkdir(parents=True)
            _write_subtitles(run_dir / "cases" / "c_zero" / "subtitles.jsonl", [])
            (run_dir / "cases" / "c_echo").mkdir(parents=True)
            _write_subtitles(
                run_dir / "cases" / "c_echo" / "subtitles.jsonl",
                [
                    {
                        "seq": 1,
                        "utterance_id": "a:1",
                        "zh": "Hello",
                        "en": "Hello",
                        "final": True,
                        "revision": 1,
                        "translation_status": "completed",
                        "translate_ms": 0,
                    }
                ],
            )
            rc = eval_pipeline.recompute_run_dir(run_dir)
            self.assertEqual(rc, 0)
            metrics = json.loads((run_dir / "metrics.json").read_text(encoding="utf-8"))
            self.assertEqual(metrics["meta"]["live_bridge_target_language"], "en")
            self.assertIsNone(metrics["cases"][0]["translation_qc"]["qc_pass_rate"])
            self.assertEqual(metrics["cases"][1]["translation_qc"]["echoed_mt"], 1)
            report = (run_dir / "report.md").read_text(encoding="utf-8")
            self.assertIn('[bridge].target_language = "en"', report)

    def test_recompute_preserves_verify_exit_code_and_checks_vram_stress(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            run_dir = Path(td)
            logs_dir = run_dir / "logs"
            logs_dir.mkdir()
            c1 = _sample_case(case_id="c_loop", language="zh", target_language="en", reference_text="你好")
            snapshot = {
                "started_utc": "2026-12-06T14:00:00Z",
                "mode": "loopback",
                "phase": "phase2-loopback",
                "iter": "smoke",
                "tag": "clean",
                "target": "jetson",
                "git_sha": "deadbeef",
                "selected_case_ids": ["c_loop"],
                "manifest": {"cases": [c1]},
            }
            (run_dir / "manifest_snapshot.json").write_text(json.dumps(snapshot), encoding="utf-8")
            cdir = run_dir / "cases" / "c_loop"
            cdir.mkdir(parents=True)
            _write_subtitles(cdir / "subtitles.jsonl", [])
            (cdir / "verify.json").write_text(
                json.dumps({"mode": "smoke", "passed": True, "strict_passed": False, "summary": {"required_passed": 9}}),
                encoding="utf-8",
            )
            (run_dir / "metrics.json").write_text(
                json.dumps(
                    {
                        "meta": {"mode": "loopback"},
                        "cases": [{"case_id": "c_loop", "repeat_index": 0, "verify_language_run": {"exit_code": 0}}],
                    }
                ),
                encoding="utf-8",
            )
            # Only 5 of 6 vram_stress step snapshots -> recompute must mark vram_stress.passed=False
            for idx, m in enumerate(eval_pipeline.VRAM_STRESS_MODES[:5], 1):
                (logs_dir / f"vram_stress_step_{idx}_{m}.json").write_text(
                    json.dumps(
                        {
                            "services_active": True,
                            "output_mode": {"applied": m, "phase": "applied", "last_error": None},
                            "rvc": {
                                "state": "streaming" if m == "rvc" else "idle",
                                "model_id": "dio-brando-v2-40k" if m == "rvc" else None,
                            },
                            "tts": {"model_loaded": m == "broadcast"},
                            "processes": {"rvc": {"restarts": 0}},
                        }
                    ),
                    encoding="utf-8",
                )
            rc = eval_pipeline.recompute_run_dir(run_dir)
            self.assertEqual(rc, 0)
            metrics = json.loads((run_dir / "metrics.json").read_text(encoding="utf-8"))
            self.assertEqual(metrics["cases"][0]["verify_language_run"]["exit_code"], 0)
            self.assertFalse(metrics["vram_stress"]["passed"])
            self.assertEqual(metrics["vram_stress"]["step_count"], 5)

    def test_phase2_script_cli_and_aloop_guard(self) -> None:
        script_path = TOOLS_DIR / "phase2_loopback_transition.sh"
        res_help = subprocess.run(["bash", str(script_path), "--help"], capture_output=True, text=True)
        self.assertEqual(res_help.returncode, 0)
        res_bad = subprocess.run(["bash", str(script_path), "--unknown-flag"], capture_output=True, text=True)
        self.assertEqual(res_bad.returncode, 2)
        text = script_path.read_text(encoding="utf-8")
        self.assertIn('"$ALOOP_OK" -ge 1', text)

    def test_gen_eval_suite_no_dead_af_trim_and_snr_doc(self) -> None:
        src = (TOOLS_DIR / "gen_eval_suite.py").read_text(encoding="utf-8")
        self.assertNotIn("af_trim", src)
        tree = ast.parse(src)
        fn = next(n for n in tree.body if isinstance(n, ast.FunctionDef) and n.name == "make_interference_wav")
        arg_names = [a.arg for a in fn.args.args]
        self.assertIn("rel_db", arg_names)

    def test_is_unfinished_tail_allows_complete_zh_endings_and_flags_true_tails(self) -> None:
        for complete in ("目前没有。", "这样就可以。", "其实不是。", "备份好了。", "是真的。", "这就是我们。"):
            self.assertFalse(eval_pipeline.is_unfinished_tail(complete, "zh"), complete)
        for unfinished in ("因为", "但是，", "所以", "如果", "虽然", "一个很大的", "好的，"):
            self.assertTrue(eval_pipeline.is_unfinished_tail(unfinished, "zh"), unfinished)
        self.assertTrue(eval_pipeline.is_unfinished_tail("...open because.", "en"))
        self.assertFalse(eval_pipeline.is_unfinished_tail("Before Friday.", "en"))

    def test_eval_pipeline_has_no_broad_except_exception_or_verify_or_true(self) -> None:
        src = (TOOLS_DIR / "eval_pipeline.py").read_text(encoding="utf-8")
        tree = ast.parse(src)
        for node in ast.walk(tree):
            if isinstance(node, ast.ExceptHandler) and isinstance(node.type, ast.Name):
                self.assertNotEqual(node.type.id, "Exception", f"Broad except Exception at line {node.lineno}")
        self.assertNotIn("Mozart/tools/verify-language-run.py", src)
        self.assertNotIn("verify.json || true", src)
        self.assertIn("VERIFY_LANGUAGE_RUN_PATH", src)


if __name__ == "__main__":
    unittest.main()
