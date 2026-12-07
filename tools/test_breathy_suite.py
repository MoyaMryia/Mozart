#!/usr/bin/env python3
"""Offline host unit tests for breathy_suite_manifest.json, gen_breathy_suite.py, and score_breathy_suite.py."""

from __future__ import annotations

import ast
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

import eval_pipeline  # noqa: E402
import gen_breathy_suite as breathy  # noqa: E402
import score_breathy_suite as scorer  # noqa: E402


class TestBreathyManifestAndGenerator(unittest.TestCase):
    def test_manifest_compatible_with_eval_pipeline_resolve(self) -> None:
        manifest = json.loads(breathy.DEFAULT_MANIFEST.read_text(encoding="utf-8"))
        self.assertEqual(manifest["schema_version"], 1)
        self.assertEqual(manifest["sample_rate_hz"], 48000)
        self.assertEqual(manifest["channels"], 2)
        self.assertEqual(manifest["sample_format"], "S16_LE")
        self.assertEqual(manifest["leading_silence_ms"], 1000)
        self.assertEqual(manifest["trailing_silence_ms"], 2500)
        self.assertEqual(manifest["trim_threshold_db"], -65)

        resolved = eval_pipeline.resolve_manifest_cases(manifest)
        self.assertGreaterEqual(len(resolved), 8)
        by_id = {c["id"]: c for c in resolved}
        for req_id in (
            "br_zh_onset_01",
            "br_zh_tail_01",
            "br_zh_xqt_01",
            "br_zh_short_01",
            "br_en_fricative_01",
            "br_en_tail_01",
            "br_en_short_01",
            "br_mixed_weak_01",
            "br_bargein_zh_01",
        ):
            self.assertIn(req_id, by_id)
            case = by_id[req_id]
            self.assertIn("breathy_checks", case)
            self.assertIn("target_speech_rms", case)
            self.assertEqual(case["trim_threshold_db"], -65)
            self.assertIn("expected_segments", case)
            self.assertGreaterEqual(case["expected_segment_count"], 1)

    def test_target_rms_math_and_generator_renders_valid_wavs_in_tempdir(self) -> None:
        self.assertAlmostEqual(breathy.target_rms_for_level_db(0.0), 0.10, places=6)
        self.assertAlmostEqual(breathy.target_rms_for_level_db(-12.0), 0.025119, places=5)
        self.assertAlmostEqual(breathy.target_rms_for_level_db(-15.0), 0.017783, places=5)

        src = (TOOLS_DIR / "gen_breathy_suite.py").read_text(encoding="utf-8")
        self.assertEqual(breathy.TRIM_THRESHOLD_DB, -65)
        self.assertEqual(breathy.TRIM_PAD_MS, 50)
        self.assertNotIn("-48dB", src)

        with tempfile.TemporaryDirectory() as td:
            out_dir = Path(td) / "breathy_wavs"
            proc = subprocess.run(
                [
                    sys.executable,
                    str(TOOLS_DIR / "gen_breathy_suite.py"),
                    "--backend",
                    "synthetic-offline",
                    "--out-dir",
                    str(out_dir),
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            resolved_path = out_dir / "manifest_resolved.json"
            self.assertTrue(resolved_path.is_file())
            resolved = json.loads(resolved_path.read_text(encoding="utf-8"))
            self.assertGreaterEqual(len(resolved["cases"]), 8)
            self.assertEqual(resolved["trim_threshold_db"], -65)

            for case in resolved["cases"]:
                wav_path = out_dir / case["wav_filename"]
                self.assertTrue(wav_path.is_file(), wav_path)
                env = breathy.wav_envelope_stats(wav_path)
                self.assertEqual(env["sample_rate_hz"], 48000)
                self.assertEqual(env["channels"], 2)
                self.assertEqual(env["sample_width_bytes"], 2)
                self.assertGreater(env["duration_ms"], 3500.0)
                self.assertEqual(env["leading_silence_rms"], 0.0)
                self.assertEqual(env["trailing_silence_rms"], 0.0)

                expected_rms = float(case["target_speech_rms"])
                self.assertAlmostEqual(
                    env["active_speech_rms"], expected_rms, delta=expected_rms * 0.15
                )
                if not case.get("short_response"):
                    self.assertAlmostEqual(
                        env["speech_rms"], expected_rms, delta=expected_rms * 0.25
                    )
                self.assertGreater(env["onset_rms"], 0.0)
                self.assertGreater(env["tail_rms"], 0.0)
                self.assertLess(env["onset_rms"], env["active_speech_rms"])
                self.assertLess(env["tail_rms"], env["active_speech_rms"])


class TestBreathyScorer(unittest.TestCase):
    def setUp(self) -> None:
        manifest = json.loads(breathy.DEFAULT_MANIFEST.read_text(encoding="utf-8"))
        self.cases = {c["id"]: c for c in manifest["cases"]}

    def test_score_breathy_case_zh_pass_and_clipped_failures(self) -> None:
        zh_case = self.cases["br_zh_onset_01"]
        ok = scorer.score_breathy_case(
            zh_case, "好像风声轻轻吹过山坡，小心确认呼吸和细微声响。"
        )
        self.assertTrue(ok["passed"], ok)
        self.assertTrue(ok["onset_preserved"])
        self.assertTrue(ok["tail_preserved"])
        self.assertEqual(ok["breathy_token_recall"], 1.0)

        clipped_onset = scorer.score_breathy_case(
            zh_case, "风声轻轻吹过山坡，小心确认呼吸和细微声响。"
        )
        self.assertFalse(clipped_onset["passed"])
        self.assertFalse(clipped_onset["onset_preserved"])
        self.assertTrue(any(r.startswith("clipped_onset") for r in clipped_onset["fail_reasons"]))

        clipped_tail = scorer.score_breathy_case(
            zh_case, "好像风声轻轻吹过山坡，小心确认呼吸和细微。"
        )
        self.assertFalse(clipped_tail["passed"])
        self.assertFalse(clipped_tail["tail_preserved"])
        self.assertTrue(any(r.startswith("swallowed_tail") for r in clipped_tail["fail_reasons"]))

        empty_hyp = scorer.score_breathy_case(zh_case, "")
        self.assertFalse(empty_hyp["passed"])
        self.assertIn("empty_hypothesis", empty_hyp["fail_reasons"])

    def test_score_breathy_case_en_mixed_and_short_responses(self) -> None:
        en_case = self.cases["br_en_fricative_01"]
        ok_en = scorer.score_breathy_case(
            en_case,
            "She softly thinks three fresh hypotheses help solve subtle threshold shifts.",
        )
        self.assertTrue(ok_en["passed"], ok_en)

        dropped_fric = scorer.score_breathy_case(
            en_case,
            "She ofly inks ree resh ypotheses elp olve ubtle reshold shifts.",
        )
        self.assertFalse(dropped_fric["passed"])
        self.assertLess(dropped_fric["breathy_token_recall"], 0.85)
        self.assertTrue(
            any(r.startswith("breathy_token_recall=") for r in dropped_fric["fail_reasons"])
        )

        mixed_case = self.cases["br_mixed_weak_01"]
        ok_mixed = scorer.score_breathy_case(
            mixed_case, "请检查 half duplex 和 soft threshold 参数是否生效。"
        )
        self.assertTrue(ok_mixed["passed"], ok_mixed)

        short_en = self.cases["br_en_short_01"]
        ok_short_en = scorer.score_breathy_case(short_en, "Yes. Fine. Thank you. Hold on. Sure.")
        self.assertTrue(ok_short_en["passed"], ok_short_en)

    def test_split_post_tts_events_and_run_dir_cli(self) -> None:
        events = [
            {"seq": 1, "audio_start_pts_ns": 1_000_000_000, "zh": "播报中", "final": True},
            {"seq": 2, "audio_start_pts_ns": 1_200_000_000, "zh": "未释放", "final": True},
            {"seq": 3, "audio_start_pts_ns": 1_300_000_000, "zh": "好像风声轻轻吹过山坡，小心确认呼吸和细微声响。", "final": True},
        ]
        during, post = scorer.split_post_tts_events(
            events, burst_end_pts_ns=1_000_000_000, delay_ms=250.0
        )
        self.assertEqual(len(during), 2)
        self.assertEqual(len(post), 1)
        self.assertEqual(post[0]["seq"], 3)

        # Wall-clock fallback must align with 1.0 * delay_s (not 0.5 * delay_s)
        wall_events = [
            {"seq": 10, "asr_emitted_at": 100.15, "zh": "during", "final": True},
            {"seq": 11, "asr_emitted_at": 100.20, "zh": "still_inside_250ms", "final": True},
            {"seq": 12, "asr_emitted_at": 100.25, "zh": "at_250ms_boundary", "final": True},
            {"seq": 13, "asr_emitted_at": 100.30, "zh": "after_250ms", "final": True},
        ]
        w_during, w_post = scorer.split_post_tts_events(
            wall_events, burst_end_ts=100.0, delay_ms=250.0
        )
        self.assertEqual([e["seq"] for e in w_during], [10, 11])
        self.assertEqual([e["seq"] for e in w_post], [12, 13])

        with tempfile.TemporaryDirectory() as td:
            sub_path = Path(td) / "subtitles.jsonl"
            sub_path.write_text(
                json.dumps({"utterance_id": "u1", "final": True, "revision": 1, "zh": "好像风声轻轻吹过山坡，小心确认呼吸和细微声响。"}) + "\n",
                encoding="utf-8",
            )
            proc = subprocess.run(
                [
                    sys.executable,
                    str(TOOLS_DIR / "score_breathy_suite.py"),
                    "--subtitles",
                    str(sub_path),
                    "--case",
                    "br_zh_onset_01",
                    "--json",
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            report = json.loads(proc.stdout)
            self.assertTrue(report["summary"]["passed"])

    def test_no_broad_except_exception_in_breathy_tools(self) -> None:
        for path in (
            TOOLS_DIR / "gen_breathy_suite.py",
            TOOLS_DIR / "score_breathy_suite.py",
            TOOLS_DIR / "test_breathy_suite.py",
        ):
            tree = ast.parse(path.read_text(encoding="utf-8"))
            for node in ast.walk(tree):
                if isinstance(node, ast.ExceptHandler) and isinstance(node.type, ast.Name):
                    self.assertNotEqual(
                        node.type.id,
                        "Exception",
                        f"Broad except Exception in {path.name}:{node.lineno}",
                    )


if __name__ == "__main__":
    unittest.main()
