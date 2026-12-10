#!/usr/bin/env python3
"""Offline host unit tests for tools/jetson-broadcast-antifeedback.py."""

from __future__ import annotations

import ast
from array import array
import importlib.util
import json
import math
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest import mock
import wave

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

SCRIPT_PATH = TOOLS_DIR / "jetson-broadcast-antifeedback.py"
_SPEC = importlib.util.spec_from_file_location("jetson_broadcast_antifeedback", SCRIPT_PATH)
assert _SPEC is not None and _SPEC.loader is not None
harness = importlib.util.module_from_spec(_SPEC)
sys.modules["jetson_broadcast_antifeedback"] = harness
_SPEC.loader.exec_module(harness)


class TestMctlProtocolLayer(unittest.TestCase):
    def test_seqpacket_socketpair_roundtrip_and_tts_echo_type(self) -> None:
        client, server = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        try:
            payload = harness.build_tts_job_payload(
                text="你好世界。",
                utterance_id="utt-001",
                issued_ns=123456789,
            )
            self.assertEqual(
                set(payload.keys()),
                {"text", "utterance_id", "issued_ns"},
            )
            req_frame = harness.pack_mctl_frame(harness.TTS_JOB_SUBMIT, 42, payload)
            server.sendall(
                harness.pack_mctl_frame(
                    harness.TTS_JOB_SUBMIT,
                    42,
                    {"status": "ok", "code": "Ok", "reason": "", "data": {"utterance_id": "utt-001"}},
                )
            )
            client.sendall(req_frame)
            srv_raw = server.recv(4096)
            cmd_type, req_id, body = harness.unpack_mctl_frame(srv_raw)
            self.assertEqual(cmd_type, harness.TTS_JOB_SUBMIT)
            self.assertEqual(req_id, 42)
            self.assertEqual(body["utterance_id"], "utt-001")

            rtype, rid, rbody = harness.unpack_mctl_frame(client.recv(4096))
            self.assertEqual(rtype, harness.TTS_JOB_SUBMIT)
            self.assertEqual(rid, 42)
            self.assertEqual(rbody["status"], "ok")

            # Verify TTS_JOB_SUBMIT (0x0610), TTS_JOB_STOP (0x0612), DAEMON_SPEECH_CLEAR (0x0109),
            # DAEMON_MIC_MIXER_SET (0x0125), PRE_SET_AEC (0x020A) via send_mctl_rpc.
            for opcode, req_body, resp_data in (
                (harness.TTS_JOB_SUBMIT, harness.build_tts_job_payload("测试播报", "utt-002"), {"utterance_id": "utt-002"}),
                (harness.TTS_JOB_STOP, {}, {"stopped": True}),
                (harness.DAEMON_SPEECH_CLEAR, {}, {"cleared": True}),
                (harness.DAEMON_MIC_MIXER_SET, harness.build_mic_mixer_payload(volume_percent=9), {"volume_percent": 9}),
                (harness.PRE_SET_AEC, {"enabled": True}, {"enabled": True}),
            ):
                server.sendall(
                    harness.pack_mctl_frame(
                        opcode,
                        99,
                        {"status": "ok", "code": "Ok", "reason": "", "data": resp_data},
                    )
                )
                reply_type, reply_body = harness.send_mctl_rpc(
                    client,
                    opcode,
                    99,
                    req_body,
                    expected_reply_types=(opcode,),
                )
                self.assertEqual(reply_type, opcode)
                self.assertEqual(reply_body["data"], resp_data)
                server.recv(4096)
        finally:
            client.close()
            server.close()

    def test_mctl_header_and_payload_validation_rejects_bad_frames(self) -> None:
        with self.assertRaises(harness.MctlProtocolError):
            harness.unpack_mctl_frame(b"short")

        bad_magic = struct.pack("<IHHII", 0xDEADBEEF, 1, 0x0102, 1, 2) + b"{}"
        with self.assertRaises(harness.MctlProtocolError):
            harness.unpack_mctl_frame(bad_magic)

        bad_ver = struct.pack("<IHHII", harness.MCTL_MAGIC, 2, 0x0102, 1, 2) + b"{}"
        with self.assertRaises(harness.MctlProtocolError):
            harness.unpack_mctl_frame(bad_ver)

        too_big = struct.pack("<IHHII", harness.MCTL_MAGIC, 1, 0x0102, 1, 65537) + b"{}"
        with self.assertRaises(harness.MctlProtocolError):
            harness.unpack_mctl_frame(too_big)

        len_mismatch = struct.pack("<IHHII", harness.MCTL_MAGIC, 1, 0x0102, 1, 5) + b"{}"
        with self.assertRaises(harness.MctlProtocolError):
            harness.unpack_mctl_frame(len_mismatch)

        with self.assertRaises(harness.MctlProtocolError):
            harness.build_tts_job_payload("   ", "utt-1")
        with self.assertRaises(harness.MctlProtocolError):
            harness.build_tts_job_payload("hello", "")
        with self.assertRaises(harness.MctlProtocolError):
            harness.build_tts_job_payload("hello", "utt-1", issued_ns=0)

    def test_mic_mixer_payload_validation_and_cli_arg_parsers(self) -> None:
        self.assertEqual(harness.build_mic_mixer_payload(volume_percent=9), {"volume_percent": 9})
        self.assertEqual(
            harness.build_mic_mixer_payload(volume_percent=60, agc_enabled=False),
            {"volume_percent": 60, "agc_enabled": False},
        )
        with self.assertRaises(harness.MctlProtocolError):
            harness.build_mic_mixer_payload()
        with self.assertRaises(harness.MctlProtocolError):
            harness.build_mic_mixer_payload(volume_percent=101)
        with self.assertRaises(harness.MctlProtocolError):
            harness.build_mic_mixer_payload(volume_percent=-1)
        with self.assertRaises(harness.MctlProtocolError):
            harness.build_mic_mixer_payload(volume_percent=True)  # type: ignore[arg-type]

        self.assertEqual(harness.parse_gains_arg("9,60,100"), [9, 60, 100])
        with self.assertRaises(ValueError):
            harness.parse_gains_arg("9,105")
        with self.assertRaises(ValueError):
            harness.parse_gains_arg("-1")

        self.assertEqual(harness.parse_release_ms_arg("250,400"), [250, 400])
        with self.assertRaises(ValueError):
            harness.parse_release_ms_arg("-5")


class TestTelemetryAndScoring(unittest.TestCase):
    def test_toml_meminfo_and_subtitles_parsing(self) -> None:
        toml = '[daemon]\npoll_interval_ms = 250 # fast\n[pre]\ncapture_device = "x"\n[bridge]\ntarget_language = "zh"\n'
        self.assertEqual(harness.extract_bridge_target_language(toml), "zh")
        self.assertEqual(harness.extract_bridge_target_language("[pre]\nx=1\n"), "en")
        self.assertEqual(harness.extract_daemon_poll_interval_ms(toml), 250)
        self.assertEqual(harness.extract_daemon_poll_interval_ms("[pre]\nx=1\n"), 1000)

        mem = "MemTotal:        8000000 kB\nMemAvailable:     754688 kB\n"
        self.assertAlmostEqual(harness.parse_meminfo_available_mib(mem) or 0.0, 737.0, places=1)

        raw_subs = "\n".join(
            [
                "{malformed json",
                json.dumps({"utterance_id": "u:1", "final": False, "revision": 0, "zh": "part"}),
                json.dumps({"utterance_id": "u:1", "final": True, "revision": 1, "zh": "first"}),
                json.dumps({"utterance_id": "u:1", "final": True, "revision": 2, "zh": "refined"}),
            ]
        )
        rows, malformed = harness.parse_subtitles_jsonl(raw_subs)
        self.assertEqual(malformed, 1)
        self.assertEqual(len(rows), 3)
        finals = harness.extract_final_subtitles(rows)
        self.assertEqual(len(finals), 1)
        self.assertEqual(finals[0]["zh"], "refined")

    def test_score_e1_aec_on_and_e2_aec_off(self) -> None:
        clean_e1 = {
            "tts_frames_played_delta": 320,
            "asr_finals_delta": 0,
            "bridge_speech_delivered_delta": 0,
            "aec_capture_clips_delta": 0,
            "subtitles_delta": [],
            "mem_available_min_mib": 850.0,
        }
        self.assertTrue(harness.score_broadcast_antifeedback_round(clean_e1, aec_expected=True)["passed"])

        leak_e1 = dict(clean_e1, asr_finals_delta=1)
        res_leak = harness.score_broadcast_antifeedback_round(leak_e1, aec_expected=True)
        self.assertFalse(res_leak["passed"])
        self.assertIn("asr_echo_leak_finals:1", res_leak["fail_reasons"])

        low_mem_e1 = dict(clean_e1, mem_available_min_mib=690.0)
        res_mem = harness.score_broadcast_antifeedback_round(low_mem_e1, aec_expected=True)
        self.assertFalse(res_mem["passed"])

        clip_e1 = dict(clean_e1, aec_capture_clips_delta=2)
        self.assertFalse(harness.score_broadcast_antifeedback_round(clip_e1, aec_expected=True)["passed"])

        e2_coupled = dict(clean_e1, asr_finals_delta=2, bridge_speech_delivered_delta=1)
        res_e2 = harness.score_broadcast_antifeedback_round(e2_coupled, aec_expected=False)
        self.assertTrue(res_e2["passed"])
        self.assertTrue(res_e2["physical_coupling_verified"])

        e2_zero_coupling = dict(clean_e1)
        res_e2_fail = harness.score_broadcast_antifeedback_round(e2_zero_coupling, aec_expected=False)
        self.assertFalse(res_e2_fail["passed"])
        self.assertIn("aec_off_zero_physical_coupling", res_e2_fail["fail_reasons"])

    def test_score_e3_double_talk_and_e5_rvc_howling(self) -> None:
        e3_ok = {
            "tts_frames_played_delta": 240,
            "asr_finals_delta": 1,
            "subtitles_delta": [{"utterance_id": "b:1", "final": True, "zh": "等一下，请暂停播报，立刻确认拾音。"}],
            "mem_available_min_mib": 910.0,
        }
        self.assertTrue(
            harness.score_double_talk_round(
                e3_ok, expected_keywords=["暂停", "拾音"], forbidden_echo_tokens=["双向打断"]
            )["passed"]
        )

        e3_echo_only = dict(
            e3_ok,
            subtitles_delta=[{"utterance_id": "b:1", "final": True, "zh": "正在进行双向打断测试。"}],
        )
        res_echo = harness.score_double_talk_round(
            e3_echo_only, expected_keywords=["暂停", "拾音"], forbidden_echo_tokens=["双向打断"]
        )
        self.assertFalse(res_echo["passed"])

        steady = [-36.0, -35.5, -36.2, -35.8, -36.1, -35.9, -36.0, -35.7, -36.1, -35.8]
        self.assertFalse(harness.detect_howling_rms(steady)["howling_detected"])

        growing = [-32.0, -28.0, -24.0, -20.0, -16.0, -12.0, -8.0, -5.0, -3.5, -2.5]
        self.assertTrue(harness.detect_howling_rms(growing)["howling_detected"])

        oscillating = [-10.0, -22.0, -9.0, -23.0, -8.5, -22.5, -9.0, -21.5]
        self.assertTrue(harness.detect_howling_rms(oscillating)["howling_detected"])

        e5_ok = {
            "speaker_state": "realtime",
            "playout_policy": "realtime_only",
            "quiet_aec_resets_delta": 0,
            "quiet_aec_capture_clips_delta": 0,
            "quiet_asr_finals_delta": 0,
            "quiet_divergent_fraction_max": 0.05,
            "rvc_frames_out_delta": 100,
            "rvc_last_error": None,
            "subtitles_delta": [{"utterance_id": "r:1", "final": True, "zh": "好像风声轻轻吹过山坡呼吸细微"}],
            "mem_available_min_mib": 900.0,
        }
        e5_res = harness.score_rvc_smoke_round(
            e5_ok, expected_speech_tokens=["好", "风", "声", "呼", "吸", "细"], rms_series_db=steady
        )
        self.assertTrue(e5_res["passed"], e5_res)
        self.assertTrue(e5_res["rvc_breathy_passthrough_preserved"])

        self.assertFalse(harness.score_rvc_smoke_round(dict(e5_ok, speaker_state="broadcast"))["passed"])
        self.assertFalse(harness.score_rvc_smoke_round(dict(e5_ok, rvc_frames_out_delta=0))["passed"])
        self.assertFalse(harness.score_rvc_smoke_round(dict(e5_ok, quiet_aec_resets_delta=2))["passed"])

    def test_before_after_comparison_against_baseline_schema(self) -> None:
        baseline_path = (
            TOOLS_DIR.parents[1] / "assets" / "out" / "20261207-1154-aec-antifeedback" / "result.json"
        )
        if baseline_path.is_file():
            baseline = json.loads(baseline_path.read_text(encoding="utf-8"))
        else:
            baseline = {
                "initial": {"mode": "direct", "translate": False, "speech": False, "aec": True},
                "rounds": [
                    {
                        "round": "r1_aec_on_en_broadcast",
                        "asr_finals_delta": 1,
                        "bridge_speech_submitted_delta": 1,
                        "bridge_speech_delivered_delta": 1,
                        "erle_db_min_max_end": [0.18, 6.19, 0.18],
                        "erl_db_min_max_end": [-3.5, 10.19, 9.75],
                        "residual_echo_max": 0.5138,
                        "aec_end": {"delay_ms": 112, "stream_delay_ms": 42},
                        "aec_resets_delta": 0,
                    },
                    {
                        "round": "r2_aec_on_zh_closed_loop",
                        "asr_finals_delta": 3,
                        "bridge_speech_submitted_delta": 3,
                        "bridge_speech_delivered_delta": 3,
                        "erle_db_min_max_end": [0.18, 6.19, 0.18],
                        "erl_db_min_max_end": [-3.5, 10.19, 9.75],
                        "residual_echo_max": 0.65,
                        "aec_end": {"delay_ms": 112, "stream_delay_ms": 42},
                        "aec_resets_delta": 0,
                    },
                    {
                        "round": "r3_aec_off_control_zh",
                        "asr_finals_delta": 3,
                        "bridge_speech_submitted_delta": 3,
                        "bridge_speech_delivered_delta": 3,
                        "erle_db_min_max_end": None,
                        "erl_db_min_max_end": None,
                        "residual_echo_max": None,
                        "aec_end": {"delay_ms": None, "stream_delay_ms": None},
                        "aec_resets_delta": 0,
                    },
                ],
            }

        fake = harness.FakeJetsonTransport()
        current = harness.run_suite(
            fake,
            harness.RunnerConfig(gains=[9], rounds=["E1", "E2"], poll_interval_s=0.01, dry_run=True),
        )
        comp = harness.build_before_after_comparison(baseline, current)
        self.assertEqual(len(comp["rounds"]), 3)
        r1 = comp["rounds"][0]
        self.assertEqual(r1["baseline_round"], "r1_aec_on_en_broadcast")
        self.assertEqual(r1["current_round"], "e1_gain9_aec_on_en_broadcast")
        self.assertLess(r1["deltas"]["asr_finals_delta"], 0)


class TestFakeTransportLifecycleAndCli(unittest.TestCase):
    def test_runner_never_calls_speech_set_and_restores_on_exception(self) -> None:
        faults = harness.FakeFaultConfig(raise_on_command="submit_tts_job")
        fake = harness.FakeJetsonTransport(faults=faults, initial_mode="direct", initial_gain_pct=9)
        cfg = harness.RunnerConfig(
            gains=[60],
            rounds=["E2", "E3"],
            poll_interval_s=0.01,
            quiet_hold_s=0.02,
            dry_run=True,
        )
        with self.assertRaises(harness.HarnessControlError):
            harness.run_suite(fake, cfg)

        self.assertEqual(fake.mode, "direct")
        self.assertTrue(fake.aec_enabled)
        self.assertFalse(fake.translate)
        self.assertEqual(fake.mic_volume_percent, 9)
        self.assertEqual(fake.playback_device, "plughw:CARD=Device,DEV=0")
        self.assertFalse(any(c[0] == "set_speech" for c in fake.calls))

    def test_runner_handles_unsupported_mixer_and_rejects_non_en_target(self) -> None:
        bad_toml = '[bridge]\ntarget_language = "zh"\n'
        fake_bad_lang = harness.FakeJetsonTransport(toml_text=bad_toml)
        with self.assertRaises(harness.HarnessControlError):
            harness.run_suite(fake_bad_lang, harness.RunnerConfig(rounds=["E1"], gains=[9], dry_run=True))

        fake_unsup = harness.FakeJetsonTransport(
            faults=harness.FakeFaultConfig(mic_mixer_supported=False)
        )
        res = harness.run_suite(
            fake_unsup,
            harness.RunnerConfig(rounds=["E1"], gains=[9], poll_interval_s=0.01, dry_run=True),
        )
        self.assertTrue(res["summary"]["passed"])

        fake_err_mixer = harness.FakeJetsonTransport(
            faults=harness.FakeFaultConfig(mic_mixer_error="card unplugged")
        )
        with self.assertRaises(harness.HarnessControlError):
            harness.run_suite(
                fake_err_mixer,
                harness.RunnerConfig(rounds=["E1"], gains=[9], poll_interval_s=0.01, dry_run=True),
            )

    def test_runner_detects_fault_injections_across_all_rounds(self) -> None:
        res_leak = harness.run_suite(
            harness.FakeJetsonTransport(faults=harness.FakeFaultConfig(echo_leak_when_aec_on=True)),
            harness.RunnerConfig(rounds=["E1"], gains=[9], poll_interval_s=0.01, dry_run=True),
        )
        self.assertFalse(res_leak["summary"]["passed"])

        res_nocoup = harness.run_suite(
            harness.FakeJetsonTransport(faults=harness.FakeFaultConfig(zero_coupling_when_aec_off=True)),
            harness.RunnerConfig(rounds=["E2"], gains=[9], poll_interval_s=0.01, dry_run=True),
        )
        self.assertFalse(res_nocoup["summary"]["passed"])

        res_barge_fail = harness.run_suite(
            harness.FakeJetsonTransport(faults=harness.FakeFaultConfig(bargein_echo_only=True)),
            harness.RunnerConfig(rounds=["E3"], gains=[9], poll_interval_s=0.01, dry_run=True),
        )
        self.assertFalse(res_barge_fail["summary"]["passed"])

        res_clip = harness.run_suite(
            harness.FakeJetsonTransport(faults=harness.FakeFaultConfig(breathy_clip_onset=True)),
            harness.RunnerConfig(rounds=["E4"], gains=[9], poll_interval_s=0.01, dry_run=True),
        )
        self.assertFalse(res_clip["summary"]["passed"])

        res_howl = harness.run_suite(
            harness.FakeJetsonTransport(faults=harness.FakeFaultConfig(rvc_howling=True)),
            harness.RunnerConfig(rounds=["E5"], gains=[9], poll_interval_s=0.01, quiet_hold_s=0.04, dry_run=True),
        )
        self.assertFalse(res_howl["summary"]["passed"])

    def test_cli_help_and_dry_run_end_to_end(self) -> None:
        res_help = subprocess.run(
            [sys.executable, str(SCRIPT_PATH), "--help"],
            capture_output=True,
            text=True,
        )
        self.assertEqual(res_help.returncode, 0, res_help.stderr)
        self.assertIn("--target", res_help.stdout)
        self.assertIn("--mode", res_help.stdout)
        self.assertIn("--compare-baseline", res_help.stdout)

        with tempfile.TemporaryDirectory() as td:
            out_dir = Path(td) / "out"
            res_dry = subprocess.run(
                [sys.executable, str(SCRIPT_PATH), "--dry-run", "--out-dir", str(out_dir)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(res_dry.returncode, 0, res_dry.stderr)
            result_json = out_dir / "result.json"
            self.assertTrue(result_json.is_file())
            data = json.loads(result_json.read_text(encoding="utf-8"))
            self.assertTrue(data["summary"]["passed"])
            # E1 (3 gains * 2 langs = 6) + E2 (1) + E3 (1) + E4 (2 release delays * 2 cases = 4) + E5 (1) = 13
            self.assertEqual(data["summary"]["total_rounds"], 13)
            self.assertEqual(data["config_checks"]["bridge_target_language"], "en")
            self.assertIn("restored", data)
            self.assertEqual(data["restored"]["mode"], "direct")

            # Also test --mode rvc --dry-run
            out_rvc = Path(td) / "out_rvc"
            res_rvc = subprocess.run(
                [sys.executable, str(SCRIPT_PATH), "--dry-run", "--mode", "rvc", "--out-dir", str(out_rvc)],
                capture_output=True,
                text=True,
            )
            self.assertEqual(res_rvc.returncode, 0, res_rvc.stderr)
            rvc_data = json.loads((out_rvc / "result.json").read_text(encoding="utf-8"))
            self.assertEqual(rvc_data["summary"]["total_rounds"], 1)
            self.assertTrue(rvc_data["rounds"][0]["rvc_breathy_passthrough_preserved"])
            self.assertEqual(rvc_data["rounds"][0]["rms_analysis_mode"], "telemetry_only")

    def test_async_mode_transition_waits_for_applied_before_tts_e5_and_restore(self) -> None:
        fake = harness.FakeJetsonTransport(
            faults=harness.FakeFaultConfig(async_mode_polls=3),
            initial_mode="direct",
        )
        res = harness.run_suite(
            fake,
            harness.RunnerConfig(
                gains=[9],
                rounds=["E1", "E5"],
                poll_interval_s=0.01,
                quiet_hold_s=0.02,
                round_window_s=0.05,
                dry_run=True,
            ),
        )
        self.assertTrue(res["summary"]["passed"], res)
        self.assertEqual(res["restored"]["mode"], "direct")
        self.assertEqual(res["restored"]["restore_errors"], [])

        # Confirm set_mode("broadcast") was followed by multiple get_status() polls before submit_tts_job
        set_bcast_idx = next(
            i for i, c in enumerate(fake.calls) if c == ("set_mode", "broadcast")
        )
        first_tts_idx = next(
            i for i, c in enumerate(fake.calls) if c[0] == "submit_tts_job"
        )
        polls_between = sum(
            1 for c in fake.calls[set_bcast_idx + 1 : first_tts_idx] if c[0] == "get_status"
        )
        self.assertGreaterEqual(polls_between, 3)

        # Confirm E5 observed speaker_state=realtime and playout_policy=realtime_only after async switch
        e5_rd = next(r for r in res["rounds"] if r["round"].endswith("rvc_smoke"))
        self.assertEqual(e5_rd["speaker_state"], "realtime")
        self.assertEqual(e5_rd["playout_policy"], "realtime_only")

        # Confirm set_translate(False) ran before E5 after E1 enabled translation
        set_rvc_idx = next(i for i, c in enumerate(fake.calls) if c == ("set_mode", "rvc"))
        self.assertIn(("set_translate", False), fake.calls[first_tts_idx:set_rvc_idx])

        # Mode transition error fails loudly
        err_fake = harness.FakeJetsonTransport(
            faults=harness.FakeFaultConfig(async_mode_polls=2, mode_transition_error="rvc_load_failed"),
        )
        with self.assertRaises(harness.HarnessControlError):
            harness._set_mode_and_wait(err_fake, "rvc", timeout_s=5.0, poll_s=0.01)

    def test_finally_isolated_cleanup_continues_when_restore_step_fails(self) -> None:
        class FailRestoreDeviceTransport(harness.FakeJetsonTransport):
            def __init__(self, *, fail_body_too: bool) -> None:
                super().__init__(initial_mode="direct", initial_gain_pct=9, initial_aec=True)
                self._fail_body_too = fail_body_too

            def set_device(self, kind: str, device: str) -> dict[str, object]:
                if kind == "playback" and device == "plughw:CARD=Device,DEV=0":
                    self.calls.append(("set_device_fail", (kind, device)))
                    raise harness.HarnessControlError("simulated device restore failure")
                return super().set_device(kind, device)

            def read_subtitles_slice(self, subtitles_path: str, offset_start: int) -> tuple[str, int]:
                if self._fail_body_too:
                    raise harness.HarnessControlError("simulated mid-E3 failure")
                return super().read_subtitles_slice(subtitles_path, offset_start)

        # Case 1: body completes, _restore_playback_device fails in finally -> remaining 4 restores still run and HarnessControlError is raised
        t1 = FailRestoreDeviceTransport(fail_body_too=False)
        with self.assertRaises(harness.HarnessControlError) as ctx:
            harness.run_suite(
                t1,
                harness.RunnerConfig(gains=[60], rounds=["E3"], poll_interval_s=0.01, round_window_s=0.04, dry_run=True),
            )
        self.assertTrue(any(e["step"] == "restore_playback_device" for e in ctx.exception.restore_errors))
        self.assertTrue(t1.aec_enabled)
        self.assertEqual(t1.mic_volume_percent, 9)
        self.assertFalse(t1.translate)
        self.assertEqual(t1.mode, "direct")

        # Case 2: mid-E3 failure AND _restore_playback_device fails in finally -> remaining restores still run
        t2 = FailRestoreDeviceTransport(fail_body_too=True)
        with self.assertRaises(harness.HarnessControlError):
            harness.run_suite(
                t2,
                harness.RunnerConfig(gains=[60], rounds=["E3"], poll_interval_s=0.01, round_window_s=0.04, dry_run=True),
            )
        self.assertTrue(t2.aec_enabled)
        self.assertEqual(t2.mic_volume_percent, 9)
        self.assertFalse(t2.translate)
        self.assertEqual(t2.mode, "direct")

    def test_amixer_parser_and_hardware_crosscheck_pass_and_mismatch(self) -> None:
        sample_mono = (
            "Simple mixer control 'Mic',0\n"
            "  Capabilities: cvolume cvolume-joined\n"
            "  Capture channels: Mono\n"
            "  Limits: Capture 0 - 3996\n"
            "  Mono: Capture 360 [9%] [1.41dB] [on]\n"
        )
        parsed = harness.parse_amixer_mic_output(sample_mono)
        self.assertEqual(parsed["control"], "Mic")
        self.assertEqual(parsed["min_raw"], 0)
        self.assertEqual(parsed["max_raw"], 3996)
        self.assertEqual(parsed["raw"], 360)
        self.assertEqual(parsed["volume_percent"], 9)
        self.assertAlmostEqual(parsed["gain_db"], 1.41, places=2)

        res = harness.run_suite(
            harness.FakeJetsonTransport(initial_gain_pct=9),
            harness.RunnerConfig(gains=[9, 60, 100], rounds=["E1"], poll_interval_s=0.01, round_window_s=0.04, dry_run=True),
        )
        self.assertTrue(res["summary"]["passed"])
        self.assertEqual(res["initial"]["amixer_capture"]["volume_percent"], 9)
        self.assertEqual(res["restored"]["amixer_capture"]["volume_percent"], 9)
        self.assertEqual(res["rounds"][0]["amixer_capture"]["volume_percent"], 9)
        self.assertEqual(res["rounds"][2]["amixer_capture"]["volume_percent"], 60)
        self.assertEqual(res["rounds"][4]["amixer_capture"]["volume_percent"], 100)

        # Mismatch > 1% fails loudly
        bad_amixer = harness.FakeJetsonTransport(
            initial_gain_pct=9,
            faults=harness.FakeFaultConfig(amixer_mismatch_percent=100),
        )
        with self.assertRaises(harness.HarnessControlError):
            harness.run_suite(
                bad_amixer,
                harness.RunnerConfig(gains=[9], rounds=["E1"], poll_interval_s=0.01, dry_run=True),
            )

    def test_e4_trims_leading_silence_records_release_telemetry_and_missing_wav_fails(self) -> None:
        import gen_breathy_suite as breathy

        with tempfile.TemporaryDirectory() as td:
            wav_dir = Path(td) / "wavs"
            breathy.generate_suite(
                manifest_path=harness.DEFAULT_BREATHY_MANIFEST,
                out_dir=wav_dir,
                backend="synthetic-offline",
                case_ids=["br_zh_onset_01", "br_en_fricative_01"],
            )

            recorded_wavs: list[tuple[str, float]] = []

            class InspectWavFakeTransport(harness.FakeJetsonTransport):
                def play_wav_dmix(
                    self,
                    wav_path: str,
                    device: str = harness.DMIX_PLAYBACK_DEVICE,
                    *,
                    remote_path: bool = False,
                ) -> None:
                    with wave.open(wav_path, "rb") as wf:
                        dur_ms = wf.getnframes() * 1000.0 / wf.getframerate()
                    recorded_wavs.append((wav_path, dur_ms))
                    super().play_wav_dmix(wav_path, device, remote_path=remote_path)

            fake = InspectWavFakeTransport()
            res = harness.run_suite(
                fake,
                harness.RunnerConfig(
                    gains=[9],
                    rounds=["E4"],
                    release_ms=[250, 400],
                    breathy_wav_dir=wav_dir,
                    poll_interval_s=0.01,
                    round_window_s=0.04,
                    dry_run=True,
                ),
            )
            self.assertTrue(res["summary"]["passed"], res)
            self.assertEqual(len(res["rounds"]), 4)
            for rd in res["rounds"]:
                self.assertIsInstance(rd["tts_idle_at_ns"], int)
                self.assertGreater(rd["tts_idle_at_ns"], 0)
                self.assertEqual(rd["trimmed_leading_silence_ms"], 1000)
                self.assertEqual(rd["requested_release_ms"], rd["release_ms"])
                self.assertAlmostEqual(
                    rd["effective_speech_onset_delay_ms"],
                    float(rd["requested_release_ms"]),
                    delta=10.0,
                )

            # Confirm trimmed WAV is ~1000 ms shorter than original WAV on disk
            orig_zh = wav_dir / "br_zh_onset_01.wav"
            with wave.open(str(orig_zh), "rb") as wf:
                orig_zh_ms = wf.getnframes() * 1000.0 / wf.getframerate()
            self.assertAlmostEqual(recorded_wavs[0][1], orig_zh_ms - 1000.0, delta=5.0)

        # Missing local WAV fails loudly on SshJetsonTransport without executing ssh/scp
        ssh_t = harness.SshJetsonTransport(host="jetson-dummy")
        with self.assertRaises(FileNotFoundError):
            ssh_t.play_wav_dmix("/nonexistent/path/missing_probe.wav")

    def test_ssh_set_aec_and_poll_interval_route_through_daemon_sock(self) -> None:
        ssh_t = harness.SshJetsonTransport(host="jetson-dummy")
        daemon_state = {"aec_enabled": True, "poll_interval_ms": 1000}

        def _mock_mctl(sock_rel: str, cmd: int, body: dict[str, object]) -> dict[str, object]:
            if sock_rel != "daemon.sock":
                raise AssertionError(f"Must NEVER connect to single-connection {sock_rel} ({cmd:#x})")
            if cmd == harness.DAEMON_CONFIG_SET:
                key = str(body["key"])
                val = str(body["value"])
                if key == "pre.aec.enabled":
                    daemon_state["aec_enabled"] = val == "true"
                elif key == "daemon.poll_interval_ms":
                    daemon_state["poll_interval_ms"] = int(val)
                else:
                    raise AssertionError(f"Unexpected config key {key}")
                return {
                    "status": "ok",
                    "data": {"key": key, "value": val, "restart_required": False, "affected": []},
                }
            if cmd == harness.DAEMON_GET_STATUS:
                return {
                    "status": "ok",
                    "data": {
                        "daemon": {"poll_interval_ms": daemon_state["poll_interval_ms"]},
                        "pre": {"aec": {"enabled": daemon_state["aec_enabled"]}},
                    },
                }
            raise AssertionError(f"Unexpected _mctl_call({sock_rel}, {cmd:#x}, {body})")

        with (
            mock.patch.object(ssh_t, "_mctl_call", side_effect=_mock_mctl) as m_call,
            mock.patch.object(ssh_t, "_ctl_cmd") as m_ctl,
        ):
            res_off = ssh_t.set_aec(False)
            res_on = ssh_t.set_aec(True)
            res_fast = ssh_t.set_poll_interval_ms(50)
            res_rest = ssh_t.set_poll_interval_ms(1000)

        m_ctl.assert_not_called()
        self.assertEqual(res_off["method"], "daemon_config_set")
        self.assertFalse(res_off["enabled"])
        self.assertEqual(res_on["method"], "daemon_config_set")
        self.assertTrue(res_on["enabled"])
        self.assertEqual(res_fast["method"], "daemon_config_set")
        self.assertEqual(res_fast["poll_interval_ms"], 50)
        self.assertEqual(res_rest["poll_interval_ms"], 1000)
        self.assertEqual(
            [c.args[:2] for c in m_call.call_args_list],
            [
                ("daemon.sock", harness.DAEMON_CONFIG_SET),
                ("daemon.sock", harness.DAEMON_GET_STATUS),
                ("daemon.sock", harness.DAEMON_CONFIG_SET),
                ("daemon.sock", harness.DAEMON_GET_STATUS),
                ("daemon.sock", harness.DAEMON_CONFIG_SET),
                ("daemon.sock", harness.DAEMON_GET_STATUS),
                ("daemon.sock", harness.DAEMON_CONFIG_SET),
                ("daemon.sock", harness.DAEMON_GET_STATUS),
            ],
        )

        for bad_interval in (0, -10, True):
            with self.assertRaises(ValueError):
                ssh_t.set_poll_interval_ms(bad_interval)  # type: ignore[arg-type]

        # Verification mismatch on DAEMON_GET_STATUS must raise HarnessControlError (no silent fallback)
        def _mismatch_mctl(sock_rel: str, cmd: int, body: dict[str, object]) -> dict[str, object]:
            if sock_rel == "daemon.sock" and cmd == harness.DAEMON_CONFIG_SET:
                return {"status": "ok", "data": {"key": body["key"], "value": body["value"]}}
            if sock_rel == "daemon.sock" and cmd == harness.DAEMON_GET_STATUS:
                return {"status": "ok", "data": {"pre": {"aec": {"enabled": True}}}}
            raise AssertionError(f"Unexpected call {sock_rel} {cmd:#x}")

        with (
            mock.patch.object(ssh_t, "_mctl_call", side_effect=_mismatch_mctl),
            mock.patch.object(ssh_t, "_ctl_cmd") as m_ctl_mm,
        ):
            with self.assertRaises(harness.HarnessControlError):
                ssh_t.set_aec(False)
        m_ctl_mm.assert_not_called()

        # DAEMON_CONFIG_SET error envelope raises HarnessControlError without falling back
        def _err_env_mctl(sock_rel: str, cmd: int, body: dict[str, object]) -> dict[str, object]:
            return {"status": "error", "code": "NotReady", "reason": "services stopped"}

        with (
            mock.patch.object(ssh_t, "_mctl_call", side_effect=_err_env_mctl),
            mock.patch.object(ssh_t, "_ctl_cmd") as m_ctl_err,
        ):
            with self.assertRaises(harness.HarnessControlError):
                ssh_t.set_aec(False)
        m_ctl_err.assert_not_called()

        # Transport-level OSError/MctlProtocolError on daemon.sock falls back to mozart-ctl config set & verifies
        def _ctl_fallback(args0: str, *rest: str) -> str:
            if (args0, *rest) == ("config", "set", "pre.aec.enabled", "true"):
                return "ok"
            if (args0, *rest) == ("status", "--json"):
                return json.dumps({"pre": {"aec": {"enabled": True}}})
            raise AssertionError(f"Unexpected _ctl_cmd({args0}, {rest})")

        with (
            mock.patch.object(ssh_t, "_mctl_call", side_effect=OSError("daemon.sock transport glitch")),
            mock.patch.object(ssh_t, "_ctl_cmd", side_effect=_ctl_fallback) as m_ctl_fb,
        ):
            res_fb = ssh_t.set_aec(True)
        self.assertEqual(res_fb["method"], "ctl_config_fallback")
        self.assertTrue(res_fb["enabled"])
        self.assertEqual(
            [c.args for c in m_ctl_fb.call_args_list],
            [
                ("config", "set", "pre.aec.enabled", "true"),
                ("status", "--json"),
            ],
        )

    def test_wait_tts_idle_handles_daemon_poller_lag_and_poll_interval_restore(self) -> None:
        # 1. PollerLaggedTransport (1.5s TTS, 1.0s initial daemon poller lag)
        class PollerLaggedTransport(harness.FakeJetsonTransport):
            def __init__(self) -> None:
                super().__init__(initial_mode="broadcast")
                self._t = 0.0
                self._tts_start_t: float | None = None
                self._tts_duration_s = 1.5
                self._poll_interval_s = 1.0
                self._last_polled_t = -1.0
                self._base_frames = 100
                self._tts_completed_for_job = True
                self._cached_st = self._compute_live()

            def now(self) -> float:
                return self._t

            def sleep(self, seconds: float) -> None:
                self._t += seconds

            def set_poll_interval_ms(self, interval_ms: int) -> dict[str, object]:
                res = super().set_poll_interval_ms(interval_ms)
                self._poll_interval_s = interval_ms / 1000.0
                self._cached_st["daemon"] = {"poll_interval_ms": interval_ms}
                return res

            def submit_tts_job(self, text: str, utterance_id: str, issued_ns: int | None = None) -> dict[str, object]:
                if not self._tts_completed_for_job:
                    self._base_frames += 75
                self._tts_start_t = self._t
                self._tts_completed_for_job = False
                return {"status": "ok", "code": "Ok", "reason": "", "data": {"utterance_id": utterance_id}}

            def _compute_live(self) -> dict[str, object]:
                base = self._build_status_dict(mode_phase="applied")
                if self._tts_start_t is None:
                    base["tts"] = {"state": "idle", "queue_depth": 0, "synthesized": 2, "model_loaded": True}
                    base["pre"]["tts_frames_played"] = self._base_frames
                    return base
                elapsed = self._t - self._tts_start_t
                if elapsed < self._tts_duration_s:
                    frames = self._base_frames + int(elapsed * 50.0)
                    base["tts"] = {"state": "synthesizing", "queue_depth": 1, "synthesized": 3, "model_loaded": True}
                    base["pre"]["tts_frames_played"] = frames
                    return base
                if not self._tts_completed_for_job:
                    self._base_frames += 75
                    self._tts_completed_for_job = True
                base["tts"] = {"state": "idle", "queue_depth": 0, "synthesized": 3, "model_loaded": True}
                base["pre"]["tts_frames_played"] = self._base_frames
                return base

            def get_status(self) -> dict[str, object]:
                self.calls.append(("get_status", None))
                if self._t - self._last_polled_t >= self._poll_interval_s:
                    self._last_polled_t = self._t
                    self._cached_st = self._compute_live()
                return self._cached_st

            get_live_tts_pre_status = get_status

        # 1a. Startup guard prevents premature 0.050s exit even under 1.0s poller lag
        lagged = PollerLaggedTransport()
        start_frames = int(lagged.get_status()["pre"]["tts_frames_played"])
        lagged.submit_tts_job("hello", "utt-lag")
        end_st, idle_t = harness._wait_tts_idle(
            lagged, timeout_s=10.0, poll_s=0.05, min_frames_played=start_frames
        )
        self.assertGreaterEqual(idle_t, 1.5)
        self.assertGreater(int(end_st["pre"]["tts_frames_played"]), start_frames)

        # 1b. Full E4 run_suite lowers poll_interval_ms to 50 ms before E4 and restores 1000 ms in finally
        lagged_e4 = PollerLaggedTransport()
        res_poller_e4 = harness.run_suite(
            lagged_e4,
            harness.RunnerConfig(
                gains=[9],
                rounds=["E4"],
                release_ms=[250],
                poll_interval_s=0.01,
                round_window_s=0.35,
                dry_run=True,
            ),
        )
        self.assertTrue(res_poller_e4["summary"]["passed"], res_poller_e4)
        self.assertEqual(lagged_e4.poll_interval_ms, 1000)
        self.assertAlmostEqual(lagged_e4._poll_interval_s, 1.0)
        self.assertEqual(res_poller_e4["initial"]["poll_interval_ms"], 1000)
        self.assertEqual(res_poller_e4["restored"]["poll_interval_ms"], 1000)
        self.assertIn(("set_poll_interval_ms", 50), lagged_e4.calls)
        self.assertIn(("set_poll_interval_ms", 1000), lagged_e4.calls)

        # 2. FakeJetsonTransport with daemon_poll_lag_polls=25: set_poll_interval_ms(50) clears lag
        # for E4 via daemon.sock and restores poll_interval_ms=1000 in finally
        fake_lag = harness.FakeJetsonTransport(
            faults=harness.FakeFaultConfig(daemon_poll_lag_polls=25),
        )
        res_lag = harness.run_suite(
            fake_lag,
            harness.RunnerConfig(
                gains=[9],
                rounds=["E4"],
                release_ms=[250],
                poll_interval_s=0.01,
                round_window_s=0.35,
                dry_run=True,
            ),
        )
        self.assertTrue(res_lag["summary"]["passed"], res_lag)
        self.assertGreater(res_lag["rounds"][0]["tts_frames_played_delta"], 0)
        self.assertIn(("get_live_tts_pre_status", None), fake_lag.calls)
        self.assertIn(("set_poll_interval_ms", 50), fake_lag.calls)
        self.assertIn(("set_poll_interval_ms", 1000), fake_lag.calls)
        self.assertEqual(fake_lag.poll_interval_ms, 1000)

        # 2b. poll_interval_ms is STILL restored in finally even if E4 throws mid-round AND
        # another restore step (restore_playback_device) fails in finally
        class FailMidE4AndRestoreDev(harness.FakeJetsonTransport):
            def __init__(self) -> None:
                super().__init__(faults=harness.FakeFaultConfig(daemon_poll_lag_polls=25))

            def set_device(self, kind: str, device: str) -> dict[str, object]:
                if kind == "playback" and device == "plughw:CARD=Device,DEV=0":
                    raise harness.HarnessControlError("simulated device restore failure")
                return super().set_device(kind, device)

            def play_wav_dmix(
                self,
                wav_path: str,
                device: str = harness.DMIX_PLAYBACK_DEVICE,
                *,
                remote_path: bool = False,
            ) -> None:
                raise harness.HarnessControlError("simulated mid-E4 failure")

        fail_e4 = FailMidE4AndRestoreDev()
        with self.assertRaises(harness.HarnessControlError):
            harness.run_suite(
                fail_e4,
                harness.RunnerConfig(
                    gains=[9],
                    rounds=["E4"],
                    release_ms=[250],
                    poll_interval_s=0.01,
                    round_window_s=0.35,
                    dry_run=True,
                ),
            )
        self.assertEqual(fail_e4.poll_interval_ms, 1000)
        self.assertIn(("set_poll_interval_ms", 50), fail_e4.calls)
        self.assertIn(("set_poll_interval_ms", 1000), fail_e4.calls)

        # 3. _wait_tts_idle fails loudly if TTS never starts/advances within active_wait_timeout_s
        stuck = harness.FakeJetsonTransport(initial_mode="broadcast")
        with self.assertRaises(harness.HarnessControlError):
            harness._wait_tts_idle(
                stuck,
                timeout_s=2.0,
                poll_s=0.05,
                min_frames_played=100,
                active_wait_timeout_s=0.25,
            )

    def test_servicelink_starvation_zero_direct_pre_tts_connections(self) -> None:
        # Simulate real live-Jetson socket topology:
        # - pre.sock & tts.sock are single-connection servers occupied persistently by daemon's
        #   ServiceLink (polling every 0.15s < 6.0s IDLE_TIMEOUT), blocking any second client.
        # - daemon.sock is multi-threaded and handles DAEMON_GET_STATUS (0x0102) & DAEMON_CONFIG_SET (0x011A).
        with tempfile.TemporaryDirectory() as td:
            run_dir = Path(td) / "run"
            run_dir.mkdir()
            pre_sock = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
            tts_sock = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
            daemon_sock = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
            pre_sock.bind(str(run_dir / "pre.sock"))
            tts_sock.bind(str(run_dir / "tts.sock"))
            daemon_sock.bind(str(run_dir / "daemon.sock"))
            pre_sock.listen(4)
            tts_sock.listen(4)
            daemon_sock.listen(8)

            stop_ev = threading.Event()
            state_lock = threading.Lock()
            shared_state = {
                "aec_enabled": True,
                "poll_interval_ms": 1000,
                "tts_frames_played": 432,
                "tts_state": "synthesizing",
                "tts_queue_depth": 1,
            }
            accept_counts = {"pre": 0, "tts": 0, "daemon": 0}
            pre_occupied = threading.Event()
            tts_occupied = threading.Event()

            def _serve_single_conn(
                srv: socket.socket,
                name: str,
                occupied_ev: threading.Event,
                reply_fn,
            ) -> None:
                srv.settimeout(0.1)
                while not stop_ev.is_set():
                    try:
                        conn, _ = srv.accept()
                    except TimeoutError:
                        continue
                    except OSError:
                        break
                    accept_counts[name] += 1
                    occupied_ev.set()
                    idle_s = 0.0
                    conn.settimeout(0.2)
                    try:
                        while not stop_ev.is_set():
                            try:
                                raw = conn.recv(4096)
                            except TimeoutError:
                                idle_s += 0.2
                                if idle_s >= 6.0:
                                    break
                                continue
                            except OSError:
                                break
                            if not raw:
                                break
                            idle_s = 0.0
                            cmd, req_id, _ = harness.unpack_mctl_frame(raw)
                            conn.sendall(harness.pack_mctl_frame(cmd, req_id, reply_fn()))
                    finally:
                        conn.close()

            def _pre_reply() -> dict[str, object]:
                with state_lock:
                    return {
                        "status": "ok",
                        "code": "Ok",
                        "reason": "",
                        "data": {
                            "tts_frames_played": shared_state["tts_frames_played"],
                            "aec": {"enabled": shared_state["aec_enabled"]},
                        },
                    }

            def _tts_reply() -> dict[str, object]:
                with state_lock:
                    return {
                        "status": "ok",
                        "code": "Ok",
                        "reason": "",
                        "data": {
                            "state": shared_state["tts_state"],
                            "queue_depth": shared_state["tts_queue_depth"],
                        },
                    }

            def _servicelink_poller(sock_path: Path, cmd: int) -> None:
                client = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
                client.settimeout(2.0)
                req_id = 1
                try:
                    client.connect(str(sock_path))
                    while not stop_ev.is_set():
                        req_id += 1
                        client.sendall(harness.pack_mctl_frame(cmd, req_id, {}))
                        raw = client.recv(4096)
                        if not raw:
                            break
                        stop_ev.wait(0.15)
                except OSError:
                    pass
                finally:
                    client.close()

            def _serve_daemon_conn(conn: socket.socket) -> None:
                conn.settimeout(2.0)
                try:
                    while not stop_ev.is_set():
                        try:
                            raw = conn.recv(4096)
                        except TimeoutError:
                            continue
                        except OSError:
                            break
                        if not raw:
                            break
                        cmd, req_id, body = harness.unpack_mctl_frame(raw)
                        with state_lock:
                            if cmd == harness.DAEMON_CONFIG_SET:
                                key = body["key"]
                                val = body["value"]
                                if key == "pre.aec.enabled":
                                    shared_state["aec_enabled"] = val == "true"
                                elif key == "daemon.poll_interval_ms":
                                    shared_state["poll_interval_ms"] = int(val)
                                resp = {
                                    "status": "ok",
                                    "code": "Ok",
                                    "reason": "",
                                    "data": {"key": key, "value": val, "restart_required": False, "affected": []},
                                }
                            elif cmd == harness.DAEMON_GET_STATUS:
                                resp = {
                                    "status": "ok",
                                    "code": "Ok",
                                    "reason": "",
                                    "data": {
                                        "daemon": {"poll_interval_ms": shared_state["poll_interval_ms"]},
                                        "pre": {
                                            "tts_frames_played": shared_state["tts_frames_played"],
                                            "aec": {"enabled": shared_state["aec_enabled"]},
                                        },
                                        "tts": {
                                            "state": shared_state["tts_state"],
                                            "queue_depth": shared_state["tts_queue_depth"],
                                        },
                                    },
                                }
                            else:
                                resp = {"status": "error", "code": "UnknownCommand", "reason": "unknown", "data": None}
                        conn.sendall(harness.pack_mctl_frame(cmd, req_id, resp))
                finally:
                    conn.close()

            def _daemon_accept_loop() -> None:
                daemon_sock.settimeout(0.1)
                workers: list[threading.Thread] = []
                while not stop_ev.is_set():
                    try:
                        conn, _ = daemon_sock.accept()
                    except TimeoutError:
                        continue
                    except OSError:
                        break
                    accept_counts["daemon"] += 1
                    w = threading.Thread(target=_serve_daemon_conn, args=(conn,), daemon=True)
                    w.start()
                    workers.append(w)
                for w in workers:
                    w.join(timeout=1.0)

            threads = [
                threading.Thread(
                    target=_serve_single_conn,
                    args=(pre_sock, "pre", pre_occupied, _pre_reply),
                    daemon=True,
                ),
                threading.Thread(
                    target=_serve_single_conn,
                    args=(tts_sock, "tts", tts_occupied, _tts_reply),
                    daemon=True,
                ),
                threading.Thread(target=_daemon_accept_loop, daemon=True),
                threading.Thread(
                    target=_servicelink_poller,
                    args=(run_dir / "pre.sock", harness.PRE_GET_STATUS),
                    daemon=True,
                ),
                threading.Thread(
                    target=_servicelink_poller,
                    args=(run_dir / "tts.sock", harness.TTS_GET_STATUS),
                    daemon=True,
                ),
            ]
            for th in threads:
                th.start()

            try:
                self.assertTrue(pre_occupied.wait(timeout=2.0))
                self.assertTrue(tts_occupied.wait(timeout=2.0))

                # Confirm direct connection to occupied pre.sock WOULD block/time out
                probe = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
                probe.settimeout(0.3)
                try:
                    probe.connect(str(run_dir / "pre.sock"))
                    probe.sendall(harness.pack_mctl_frame(harness.PRE_GET_STATUS, 999, {}))
                    with self.assertRaises(TimeoutError):
                        probe.recv(4096)
                finally:
                    probe.close()

                ssh_live = harness.SshJetsonTransport(host="jetson-dummy", runtime_dir=td)

                def _local_ssh(remote_cmd: str, stdin_bytes: bytes | None = None) -> str:
                    proc = subprocess.run(
                        ["bash", "-c", remote_cmd],
                        input=stdin_bytes,
                        capture_output=True,
                        check=True,
                    )
                    return proc.stdout.decode("utf-8")

                t0 = time.monotonic()
                with mock.patch.object(ssh_live, "_ssh", side_effect=_local_ssh):
                    res_off = ssh_live.set_aec(False)
                    live_st = ssh_live.get_live_tts_pre_status()
                    res_poll_fast = ssh_live.set_poll_interval_ms(50)
                    res_on = ssh_live.set_aec(True)
                    res_poll_rest = ssh_live.set_poll_interval_ms(1000)
                elapsed = time.monotonic() - t0

                self.assertLess(elapsed, 3.0)
                self.assertFalse(res_off["enabled"])
                self.assertTrue(res_on["enabled"])
                self.assertEqual(res_poll_fast["poll_interval_ms"], 50)
                self.assertEqual(res_poll_rest["poll_interval_ms"], 1000)
                self.assertEqual(live_st["tts"]["state"], "synthesizing")
                self.assertEqual(live_st["tts"]["queue_depth"], 1)
                self.assertEqual(live_st["pre"]["tts_frames_played"], 432)
                self.assertFalse(live_st["pre"]["aec"]["enabled"])
                self.assertEqual(accept_counts["pre"], 1)
                self.assertEqual(accept_counts["tts"], 1)
                self.assertGreaterEqual(accept_counts["daemon"], 9)
            finally:
                stop_ev.set()
                for th in threads:
                    th.join(timeout=2.0)
                pre_sock.close()
                tts_sock.close()
                daemon_sock.close()

    def test_amixer_capture_switch_off_detection(self) -> None:
        muted_mono = (
            "Simple mixer control 'Mic',0\n"
            "  Capabilities: cvolume cswitch cvolume-joined cswitch-joined\n"
            "  Capture channels: Mono\n"
            "  Limits: Capture 0 - 3996\n"
            "  Mono: Capture 360 [9%] [1.41dB] [off]\n"
        )
        parsed_muted = harness.parse_amixer_mic_output(muted_mono)
        self.assertEqual(parsed_muted["volume_percent"], 9)
        self.assertEqual(parsed_muted["capture_switches"], [False])
        self.assertIs(parsed_muted["capture_switch_on"], False)

        stereo_partial_off = (
            "Simple mixer control 'Mic',0\n"
            "  Front Left: Capture 2398 [60%] [9.37dB] [on]\n"
            "  Front Right: Capture 2398 [60%] [9.37dB] [off]\n"
        )
        parsed_partial = harness.parse_amixer_mic_output(stereo_partial_off)
        self.assertEqual(parsed_partial["capture_switches"], [True, False])
        self.assertIs(parsed_partial["capture_switch_on"], False)

        no_switch = (
            "Simple mixer control 'Mic',0\n"
            "  Mono: Capture 360 [9%] [1.41dB]\n"
        )
        self.assertIsNone(harness.parse_amixer_mic_output(no_switch)["capture_switch_on"])

        muted_fake = harness.FakeJetsonTransport(
            initial_gain_pct=9,
            faults=harness.FakeFaultConfig(amixer_capture_muted=True),
        )
        with self.assertRaises(harness.HarnessControlError) as ctx:
            harness.run_suite(
                muted_fake,
                harness.RunnerConfig(gains=[9], rounds=["E1"], poll_interval_s=0.01, dry_run=True),
            )
        self.assertIn("[off]", str(ctx.exception))

    def test_rvc_and_double_talk_allow_non_en_target_language_and_howling_rms_fixes(self) -> None:
        zh_toml = '[bridge]\ntarget_language = "zh"\n'
        res_rvc = harness.run_suite(
            harness.FakeJetsonTransport(toml_text=zh_toml),
            harness.RunnerConfig(gains=[9], rounds=["E5"], poll_interval_s=0.01, quiet_hold_s=0.02, round_window_s=0.04, dry_run=True),
        )
        self.assertTrue(res_rvc["summary"]["passed"])
        self.assertFalse(res_rvc["config_checks"]["target_language_enforced"])

        res_dt = harness.run_suite(
            harness.FakeJetsonTransport(toml_text=zh_toml),
            harness.RunnerConfig(gains=[9], rounds=["E3"], poll_interval_s=0.01, round_window_s=0.04, dry_run=True),
        )
        self.assertTrue(res_dt["summary"]["passed"])

        # Normal intermittent speech pauses (-52 to -13.5 dBFS) must NOT trigger howling
        speech_pauses = [-52.0, -50.0, -16.0, -13.5, -18.0, -51.0, -49.0, -15.0, -14.0, -50.0, -53.0, -48.0]
        self.assertFalse(harness.detect_howling_rms(speech_pauses)["howling_detected"])

        # Sustained high-floor oscillation MUST trigger howling
        sustained_howl = [-10.0, -22.0, -9.0, -23.0, -8.5, -22.5, -9.0, -21.5]
        self.assertTrue(harness.detect_howling_rms(sustained_howl)["howling_detected"])

        # E5 with real PCM16 howling WAV vs quiet WAV
        with tempfile.TemporaryDirectory() as td:
            howl_wav = Path(td) / "howl.wav"
            samples = array("h")
            sr = 16000
            for i in range(int(sr * 1.0)):
                amp = min(0.92, 0.015 * (65.0 ** (i / (sr * 1.0))))
                val = int(max(-0.98, min(0.98, amp * math.sin(2.0 * math.pi * 1200.0 * i / sr))) * 32767)
                samples.append(val)
            if sys.byteorder != "little":
                samples.byteswap()
            with wave.open(str(howl_wav), "wb") as wf:
                wf.setnchannels(1)
                wf.setsampwidth(2)
                wf.setframerate(sr)
                wf.writeframes(samples.tobytes())

            res_howl_wav = harness.run_suite(
                harness.FakeJetsonTransport(),
                harness.RunnerConfig(
                    gains=[9],
                    rounds=["E5"],
                    rvc_capture_wav=howl_wav,
                    poll_interval_s=0.01,
                    quiet_hold_s=0.02,
                    round_window_s=0.04,
                    dry_run=True,
                ),
            )
            self.assertFalse(res_howl_wav["summary"]["passed"])
            self.assertEqual(res_howl_wav["rounds"][0]["rms_analysis_mode"], "wav_pcm_rms")

    def test_double_talk_hybrid_echo_leak_and_seqpacket_py_bounds_and_0x0610_only(self) -> None:
        # Hybrid transcript with BOTH barge-in keywords AND echo tokens must fail
        e3_hybrid = {
            "tts_frames_played_delta": 240,
            "asr_finals_delta": 1,
            "subtitles_delta": [
                {
                    "utterance_id": "b:1",
                    "final": True,
                    "zh": "这是一段用于双讲打断验证的长句播报口令。等一下，请暂停播报，立刻确认现场麦克风拾音。",
                }
            ],
            "mem_available_min_mib": 910.0,
        }
        res_hybrid = harness.score_double_talk_round(
            e3_hybrid,
            expected_keywords=["等", "请", "暂", "停", "拾", "音"],
            forbidden_echo_tokens=["双讲", "打断", "长句", "口令"],
        )
        self.assertFalse(res_hybrid["passed"])
        self.assertGreaterEqual(res_hybrid["keyword_recall"], 0.5)
        self.assertIn("tts_echo_leak_during_double_talk", res_hybrid["fail_reasons"])

        # SshJetsonTransport.submit_tts_job accepts 0x0610 only and rejects 0x0611
        ssh_t = harness.SshJetsonTransport(host="jetson-dummy")
        bad_reply = json.dumps({"reply_type": harness.TTS_JOB_REPLY, "request_id": 101, "body": {"status": "ok"}})
        with mock.patch.object(ssh_t, "_ssh", return_value=bad_reply):
            with self.assertRaises(harness.MctlProtocolError):
                ssh_t.submit_tts_job("hello", "utt-0611")

        good_reply = json.dumps({"reply_type": harness.TTS_JOB_SUBMIT, "request_id": 102, "body": {"status": "ok"}})
        with mock.patch.object(ssh_t, "_ssh", return_value=good_reply):
            ok_body = ssh_t.submit_tts_job("hello", "utt-0610")
        self.assertEqual(ok_body["status"], "ok")

        # REMOTE_SEQPACKET_PY rejects mismatched body_len (blen=10 with 2-byte {}) over real SOCK_SEQPACKET
        with tempfile.TemporaryDirectory() as td:
            sock_path = Path(td) / "probe.sock"
            srv = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
            srv.bind(str(sock_path))
            srv.listen(2)

            def _serve_bad(blen_val: int) -> None:
                conn, _ = srv.accept()
                try:
                    req = conn.recv(4096)
                    _, _, _, req_id, _ = harness.MCTL_HEADER_STRUCT.unpack_from(req, 0)
                    bad_frame = harness.MCTL_HEADER_STRUCT.pack(
                        harness.MCTL_MAGIC, harness.MCTL_VERSION, harness.TTS_JOB_SUBMIT, req_id, blen_val
                    ) + b"{}"
                    conn.sendall(bad_frame)
                finally:
                    conn.close()

            try:
                for bad_blen in (10, 65537):
                    th = threading.Thread(target=_serve_bad, args=(bad_blen,), daemon=True)
                    th.start()
                    proc = subprocess.run(
                        [sys.executable, "-c", harness.REMOTE_SEQPACKET_PY, str(sock_path), "0x610", "101"],
                        input=b"{}",
                        capture_output=True,
                    )
                    th.join(timeout=2.0)
                    self.assertEqual(proc.returncode, 0, proc.stderr.decode("utf-8", errors="replace"))
                    err_env = json.loads(proc.stdout.decode("utf-8"))
                    self.assertIs(err_env.get("__mctl_transport_error__"), True)
                    self.assertEqual(err_env.get("kind"), "protocol")
                    self.assertIn("bad_body_len", err_env.get("detail", ""))
                    with mock.patch.object(ssh_t, "_ssh", return_value=proc.stdout.decode("utf-8")):
                        with self.assertRaises(harness.MctlProtocolError):
                            ssh_t._mctl_call("tts-jobs.sock", harness.TTS_JOB_SUBMIT, {})
            finally:
                srv.close()

    def test_ssh_set_config_and_get_status_real_seqpacket_fallback_and_errors(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            run_dir = Path(td) / "run"
            run_dir.mkdir()
            sock_path = run_dir / "daemon.sock"
            srv = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
            srv.bind(str(sock_path))
            srv.listen(8)

            stop_ev = threading.Event()
            mode_lock = threading.Lock()
            reply_mode = {"kind": "malformed_json"}

            def _serve_daemon_once_loop() -> None:
                srv.settimeout(0.1)
                while not stop_ev.is_set():
                    try:
                        conn, _ = srv.accept()
                    except TimeoutError:
                        continue
                    except OSError:
                        break
                    try:
                        raw = conn.recv(4096)
                        if not raw:
                            continue
                        cmd, req_id, _ = harness.unpack_mctl_frame(raw)
                        with mode_lock:
                            kind = reply_mode["kind"]
                        if kind == "malformed_json":
                            hdr = harness.MCTL_HEADER_STRUCT.pack(
                                harness.MCTL_MAGIC,
                                harness.MCTL_VERSION,
                                cmd,
                                req_id,
                                len(b"{not_valid_json"),
                            )
                            conn.sendall(hdr + b"{not_valid_json")
                        elif kind == "close_no_reply":
                            pass
                        elif kind == "error_reply":
                            err_frame = harness.pack_mctl_frame(
                                cmd,
                                req_id,
                                {"status": "error", "code": "NotReady", "reason": "daemon busy", "data": None},
                            )
                            conn.sendall(err_frame)
                    finally:
                        conn.close()

            th = threading.Thread(target=_serve_daemon_once_loop, daemon=True)
            th.start()

            ssh_t = harness.SshJetsonTransport(host="jetson-dummy", runtime_dir=td)

            def _local_ssh(remote_cmd: str, stdin_bytes: bytes | None = None) -> str:
                proc = subprocess.run(["bash", "-c", remote_cmd], input=stdin_bytes, capture_output=True)
                if proc.returncode != 0:
                    err = proc.stderr.decode("utf-8", errors="replace").strip()
                    raise harness.HarnessControlError(f"SSH command failed ({proc.returncode}): {err}")
                return proc.stdout.decode("utf-8", errors="replace")

            def _fake_ctl(*args: str) -> str:
                if args == ("config", "set", "pre.aec.enabled", "false"):
                    return "ok"
                if args == ("status", "--json"):
                    return json.dumps({"daemon": {"poll_interval_ms": 1000}, "pre": {"aec": {"enabled": False}}})
                raise AssertionError(f"Unexpected _ctl_cmd({args})")

            try:
                # (a) malformed JSON & (b) closed socket (short_reply:0) fall back to _ctl_cmd
                for scenario in ("malformed_json", "close_no_reply"):
                    with mode_lock:
                        reply_mode["kind"] = scenario
                    with (
                        mock.patch.object(ssh_t, "_ssh", side_effect=_local_ssh),
                        mock.patch.object(ssh_t, "_ctl_cmd", side_effect=_fake_ctl) as m_ctl,
                    ):
                        cfg_res = ssh_t.set_config("pre.aec.enabled", "false")
                        st_res = ssh_t.get_status()
                    self.assertEqual(cfg_res["method"], "ctl_config_fallback", scenario)
                    self.assertEqual(st_res["daemon"]["poll_interval_ms"], 1000, scenario)
                    self.assertEqual(
                        [c.args for c in m_ctl.call_args_list],
                        [
                            ("config", "set", "pre.aec.enabled", "false"),
                            ("status", "--json"),
                        ],
                        scenario,
                    )

                # (d) valid {"status": "error", ...} MCTL reply raises HarnessControlError WITHOUT fallback
                with mode_lock:
                    reply_mode["kind"] = "error_reply"
                with (
                    mock.patch.object(ssh_t, "_ssh", side_effect=_local_ssh),
                    mock.patch.object(ssh_t, "_ctl_cmd", side_effect=_fake_ctl) as m_ctl_err,
                ):
                    with self.assertRaises(harness.HarnessControlError):
                        ssh_t.set_config("pre.aec.enabled", "false")
                    with self.assertRaises(harness.HarnessControlError):
                        ssh_t.get_status()
                m_ctl_err.assert_not_called()

                # (e) real SSH failure (non-zero exit from _ssh) raises HarnessControlError WITHOUT fallback
                def _ssh_drop(_remote_cmd: str, stdin_bytes: bytes | None = None) -> str:
                    return _local_ssh("exit 255", stdin_bytes=stdin_bytes)

                with (
                    mock.patch.object(ssh_t, "_ssh", side_effect=_ssh_drop),
                    mock.patch.object(ssh_t, "_ctl_cmd", side_effect=_fake_ctl) as m_ctl_ssh,
                ):
                    with self.assertRaises(harness.HarnessControlError):
                        ssh_t.set_config("pre.aec.enabled", "false")
                    with self.assertRaises(harness.HarnessControlError):
                        ssh_t.get_status()
                m_ctl_ssh.assert_not_called()
            finally:
                stop_ev.set()
                th.join(timeout=2.0)
                srv.close()

            # (c) missing daemon.sock (FileNotFoundError) falls back to _ctl_cmd
            sock_path.unlink(missing_ok=True)
            with (
                mock.patch.object(ssh_t, "_ssh", side_effect=_local_ssh),
                mock.patch.object(ssh_t, "_ctl_cmd", side_effect=_fake_ctl) as m_ctl_missing,
            ):
                cfg_res_m = ssh_t.set_config("pre.aec.enabled", "false")
                st_res_m = ssh_t.get_status()
            self.assertEqual(cfg_res_m["method"], "ctl_config_fallback")
            self.assertEqual(st_res_m["daemon"]["poll_interval_ms"], 1000)
            self.assertEqual(
                [c.args for c in m_ctl_missing.call_args_list],
                [
                    ("config", "set", "pre.aec.enabled", "false"),
                    ("status", "--json"),
                ],
            )

    def test_run_suite_mid_setup_poll_interval_and_mid_e2_aec_restore(self) -> None:
        # 1. Mid-setup raise in set_poll_interval_ms(50) after mutating state -> finally restores 1000
        class MutateThenFailPollSetup(harness.FakeJetsonTransport):
            def set_poll_interval_ms(self, interval_ms: int) -> dict[str, object]:
                if interval_ms == 50:
                    self.calls.append(("set_poll_interval_ms", interval_ms))
                    self.poll_interval_ms = 50
                    raise harness.HarnessControlError("simulated get_status mismatch after mutating poll_interval_ms=50")
                return super().set_poll_interval_ms(interval_ms)

        poll_tr = MutateThenFailPollSetup()
        with self.assertRaises(harness.HarnessControlError):
            harness.run_suite(
                poll_tr,
                harness.RunnerConfig(
                    gains=[9],
                    rounds=["E4"],
                    release_ms=[250],
                    poll_interval_s=0.01,
                    round_window_s=0.05,
                    dry_run=True,
                ),
            )
        self.assertEqual(poll_tr.poll_interval_ms, 1000)
        self.assertEqual(
            [c for c in poll_tr.calls if c[0] == "set_poll_interval_ms"],
            [("set_poll_interval_ms", 50), ("set_poll_interval_ms", 1000)],
        )

        # 2. Mid-E2 raise in set_aec(False) after mutating state -> finally restores True
        class MutateThenFailAecE2(harness.FakeJetsonTransport):
            def set_aec(self, enabled: bool) -> dict[str, object]:
                if not enabled:
                    self.calls.append(("set_aec", False))
                    self.aec_enabled = False
                    raise harness.HarnessControlError("simulated get_status mismatch after mutating pre.aec.enabled=false")
                return super().set_aec(enabled)

        aec_tr = MutateThenFailAecE2(initial_aec=True)
        with self.assertRaises(harness.HarnessControlError):
            harness.run_suite(
                aec_tr,
                harness.RunnerConfig(
                    gains=[9],
                    rounds=["E2"],
                    poll_interval_s=0.01,
                    round_window_s=0.05,
                    dry_run=True,
                ),
            )
        self.assertTrue(aec_tr.aec_enabled)
        self.assertEqual(
            [c for c in aec_tr.calls if c[0] == "set_aec"],
            [("set_aec", False), ("set_aec", True)],
        )

        # 3. E4 drain sleep uses 5.0s cap (2000ms -> 2.05s; 10000ms -> 5.0s)
        class SleepSpyTransport(harness.FakeJetsonTransport):
            def __init__(self, initial_poll_ms: int) -> None:
                super().__init__(
                    toml_text=(
                        '[pre]\n'
                        'capture_device = "plughw:CARD=MIC,DEV=0"\n'
                        'playback_device = "plughw:CARD=Device,DEV=0"\n\n'
                        '[bridge]\n'
                        'target_language = "en"\n\n'
                        '[daemon]\n'
                        f'poll_interval_ms = {initial_poll_ms}\n'
                    )
                )
                self.drain_sleep_s: float | None = None
                self._awaiting_drain_sleep = False

            def set_poll_interval_ms(self, interval_ms: int) -> dict[str, object]:
                res = super().set_poll_interval_ms(interval_ms)
                if interval_ms == 50:
                    self._awaiting_drain_sleep = True
                return res

            def sleep(self, seconds: float) -> None:
                if self._awaiting_drain_sleep:
                    self.drain_sleep_s = seconds
                    self._awaiting_drain_sleep = False
                super().sleep(seconds)

        spy_2000 = SleepSpyTransport(2000)
        harness.run_suite(
            spy_2000,
            harness.RunnerConfig(
                gains=[9],
                rounds=["E4"],
                release_ms=[250],
                poll_interval_s=0.01,
                round_window_s=0.05,
                dry_run=True,
            ),
        )
        self.assertIsNotNone(spy_2000.drain_sleep_s)
        self.assertAlmostEqual(spy_2000.drain_sleep_s or 0.0, 2.05, places=6)
        self.assertEqual(spy_2000.poll_interval_ms, 2000)

        spy_10000 = SleepSpyTransport(10000)
        harness.run_suite(
            spy_10000,
            harness.RunnerConfig(
                gains=[9],
                rounds=["E4"],
                release_ms=[250],
                poll_interval_s=0.01,
                round_window_s=0.05,
                dry_run=True,
            ),
        )
        self.assertIsNotNone(spy_10000.drain_sleep_s)
        self.assertAlmostEqual(spy_10000.drain_sleep_s or 0.0, 5.0, places=6)
        self.assertEqual(spy_10000.poll_interval_ms, 10000)

    def test_prepare_dmix_wav_trims_silence_and_boosts_quiet_speech(self) -> None:
        from array import array
        import math
        import tempfile
        import wave

        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            quiet_src = tmp_dir / "quiet.wav"
            quiet_dst = tmp_dir / "quiet_out.wav"
            sr = 48000
            # 200 ms leading silence + 200 ms quiet tone (~0.02 RMS)
            silence = [0] * int(0.2 * sr)
            tone = [int(round(920 * math.sin(2.0 * math.pi * 440.0 * i / sr))) for i in range(int(0.2 * sr))]
            with wave.open(str(quiet_src), "wb") as wf:
                wf.setnchannels(1)
                wf.setsampwidth(2)
                wf.setframerate(sr)
                wf.writeframes(array("h", silence + tone).tobytes())

            trimmed_ms = harness.prepare_dmix_wav(
                quiet_src,
                quiet_dst,
                leading_silence_ms=100,
                target_rms=0.16,
            )
            self.assertEqual(trimmed_ms, 100)
            with wave.open(str(quiet_dst), "rb") as wf:
                out = array("h")
                out.frombytes(wf.readframes(wf.getnframes()))
            self.assertEqual(len(out), len(silence) - int(0.1 * sr) + len(tone))
            active_sq = [float(s) * float(s) / (32768.0 * 32768.0) for s in out if abs(s) > 3]
            rms = math.sqrt(sum(active_sq) / len(active_sq))
            peak = max(abs(s) for s in out) / 32768.0
            self.assertGreater(rms, 0.14)
            self.assertLessEqual(peak, 0.93)

            # Loud audio already above target_rms should not be boosted.
            loud_src = tmp_dir / "loud.wav"
            loud_dst = tmp_dir / "loud_out.wav"
            loud_tone = [int(round(12000 * math.sin(2.0 * math.pi * 440.0 * i / sr))) for i in range(int(0.2 * sr))]
            with wave.open(str(loud_src), "wb") as wf:
                wf.setnchannels(1)
                wf.setsampwidth(2)
                wf.setframerate(sr)
                wf.writeframes(array("h", loud_tone).tobytes())
            harness.prepare_dmix_wav(loud_src, loud_dst, leading_silence_ms=0, target_rms=0.16)
            with wave.open(str(loud_dst), "rb") as wf:
                loud_out = array("h")
                loud_out.frombytes(wf.readframes(wf.getnframes()))
            self.assertEqual(list(loud_out), loud_tone)

    def test_poll_broadcast_tts_window_waits_for_tts_idle_plus_settle(self) -> None:
        class TtsWindowTransport(harness.FakeJetsonTransport):
            def __init__(self) -> None:
                super().__init__()
                self._tick = 0
                self._t = 0.0

            def now(self) -> float:
                return self._t

            def sleep(self, seconds: float) -> None:
                self._t += float(seconds)

            def get_status(self) -> dict[str, Any]:
                self._tick += 1
                if self._tick <= 3:
                    tts_frames = self._tick * 50
                    tts_state = "synthesizing"
                    tts_q = 1
                else:
                    tts_frames = 150
                    tts_state = "idle"
                    tts_q = 0
                return {
                    "pre": {
                        "tts_frames_played": tts_frames,
                        "speaker_state": "playing" if tts_q else "idle",
                        "aec": {"enabled": True, "active": True},
                    },
                    "tts": {"state": tts_state, "queue_depth": tts_q, "synthesized": 1},
                    "asr": {"finals": 0},
                    "bridge": {"speech_submitted": 0, "translated": 0},
                }

        tr = TtsWindowTransport()
        base = {
            "pre": {"tts_frames_played": 0},
            "tts": {"synthesized": 0},
            "asr": {"finals": 0},
            "bridge": {"speech_submitted": 0},
        }
        tl, _mem_min, _st1, dur = harness._poll_broadcast_tts_window(
            tr,
            min_duration_s=0.5,
            poll_interval_s=0.5,
            base_status=base,
            dry_run=False,
            settle_after_idle_s=1.0,
            max_duration_s=10.0,
        )
        # Ticks 1..3 active (t=0, 0.5, 1.0), tick 4 idle_since=1.5, tick 5 t=2.0 (0.5s idle), tick 6 t=2.5 (1.0s idle -> break)
        self.assertEqual(len(tl), 6)
        self.assertAlmostEqual(dur, 2.5, places=2)

    def test_no_broad_except_exception_in_new_tools(self) -> None:
        for path in (
            SCRIPT_PATH,
            TOOLS_DIR / "gen_breathy_suite.py",
            TOOLS_DIR / "score_breathy_suite.py",
            TOOLS_DIR / "test_jetson_broadcast_antifeedback.py",
            TOOLS_DIR / "test_breathy_suite.py",
        ):
            tree = ast.parse(path.read_text(encoding="utf-8"))
            for node in ast.walk(tree):
                if isinstance(node, ast.ExceptHandler):
                    self.assertIsNotNone(node.type, f"Bare except in {path.name}:{node.lineno}")
                    if isinstance(node.type, ast.Name):
                        self.assertNotIn(
                            node.type.id,
                            ("Exception", "BaseException"),
                            f"Broad except {node.type.id} in {path.name}:{node.lineno}",
                        )


if __name__ == "__main__":
    unittest.main()
