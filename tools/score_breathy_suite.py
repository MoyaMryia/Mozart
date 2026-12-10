#!/usr/bin/env python3
"""Deterministic scorer for the low-gain breathy-consonant suite and post-TTS release windows."""

from __future__ import annotations

import argparse
from collections import Counter
import json
from pathlib import Path
import sys
from typing import Any

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

import eval_pipeline  # noqa: E402

DEFAULT_MANIFEST = TOOLS_DIR / "breathy_suite_manifest.json"


def tokenize_for_lang(text: str, language: str) -> list[str]:
    if language == "zh":
        return list(eval_pipeline.norm_zh(text))
    if language == "en":
        return eval_pipeline.norm_en(text)
    return eval_pipeline.norm_mixed(text)


def ordered_subsequence_match(needles: list[str], haystack: list[str]) -> bool:
    if not needles:
        return True
    idx = 0
    for item in haystack:
        if item == needles[idx]:
            idx += 1
            if idx == len(needles):
                return True
    return False


def _join_segments(texts: list[str], language: str) -> str:
    cleaned = [t.strip() for t in texts if isinstance(t, str) and t.strip()]
    if not cleaned:
        return ""
    if language == "zh":
        return "".join(cleaned)
    return " ".join(cleaned)


def extract_hypothesis_from_records(records: list[dict[str, Any]], language: str) -> str:
    parts: list[str] = []
    for rec in records:
        if "latest" in rec and isinstance(rec["latest"], dict):
            row = rec["latest"]
        else:
            row = rec
        if row.get("final") is False:
            continue
        txt = row.get("zh")
        if isinstance(txt, str) and txt.strip():
            parts.append(txt.strip())
    return _join_segments(parts, language)


def extract_hypothesis_from_jsonl(raw_jsonl: str, language: str) -> str:
    records, _ = eval_pipeline.parse_latest_subtitle_records(raw_jsonl)
    return extract_hypothesis_from_records(records, language)


def extract_hypothesis_from_subtitles(subtitles_path: Path, language: str) -> str:
    if not subtitles_path.is_file():
        return ""
    raw = subtitles_path.read_text(encoding="utf-8", errors="replace")
    return extract_hypothesis_from_jsonl(raw, language)


def _extract_breathy_checks(case: dict[str, Any]) -> dict[str, Any]:
    """Support canonical `breathy_checks` and legacy `breathy_assertions` schemas."""
    checks = case.get("breathy_checks")
    if isinstance(checks, dict):
        return {
            "required_onsets": list(checks.get("required_onsets") or []),
            "required_tails": list(checks.get("required_tails") or []),
            "required_tokens": list(checks.get("required_tokens") or []),
            "max_error_rate": float(checks.get("max_error_rate", 0.25)),
            "min_token_recall": float(checks.get("min_token_recall", 0.85)),
        }
    legacy = case.get("breathy_assertions")
    if isinstance(legacy, dict):
        return {
            "required_onsets": list(legacy.get("onset_tokens") or []),
            "required_tails": list(legacy.get("tail_tokens") or []),
            "required_tokens": list(legacy.get("target_consonant_tokens") or []),
            "max_error_rate": float(legacy.get("max_error_rate", 0.25)),
            "min_token_recall": float(legacy.get("min_token_recall", 0.85)),
        }
    return {
        "required_onsets": [],
        "required_tails": [],
        "required_tokens": [],
        "max_error_rate": 0.25,
        "min_token_recall": 0.85,
    }


def score_breathy_case(
    case: dict[str, Any],
    hypothesis_text: str,
    *,
    min_recall: float | None = None,
) -> dict[str, Any]:
    case_id = str(case.get("id", "unknown"))
    language = str(case.get("language", "zh"))
    ref_text = str(case.get("reference_text", ""))
    checks = _extract_breathy_checks(case)

    required_onsets = [
        tok
        for raw in checks["required_onsets"]
        for tok in tokenize_for_lang(str(raw), language)
    ]
    required_tails = [
        tok
        for raw in checks["required_tails"]
        for tok in tokenize_for_lang(str(raw), language)
    ]
    required_tokens = [
        tok
        for raw in checks["required_tokens"]
        for tok in tokenize_for_lang(str(raw), language)
    ]
    max_error_rate = float(checks["max_error_rate"])
    min_token_recall = float(min_recall if min_recall is not None else checks["min_token_recall"])

    hyp_clean = hypothesis_text or ""
    err_info = eval_pipeline.compute_error_rate(ref_text, hyp_clean, language)
    ref_tokens = tokenize_for_lang(ref_text, language)
    hyp_tokens = tokenize_for_lang(hyp_clean, language)

    prefix_window = hyp_tokens[: max(len(required_onsets) + 2, 4)] if hyp_tokens else []
    suffix_window = hyp_tokens[-max(len(required_tails) + 2, 4) :] if hyp_tokens else []

    onset_preserved = bool(hyp_tokens) and ordered_subsequence_match(required_onsets, prefix_window)
    tail_preserved = bool(hyp_tokens) and ordered_subsequence_match(required_tails, suffix_window)
    missing_onsets = (
        []
        if onset_preserved
        else [tok for tok in required_onsets if tok not in prefix_window] or list(required_onsets)
    )
    missing_tails = (
        []
        if tail_preserved
        else [tok for tok in required_tails if tok not in suffix_window] or list(required_tails)
    )

    if required_tokens:
        hyp_counts = Counter(hyp_tokens)
        target_counts = Counter(required_tokens)
        matched = sum(min(hyp_counts[tok], cnt) for tok, cnt in target_counts.items())
        breathy_token_recall = round(matched / len(required_tokens), 4)
        missing_tokens = [tok for tok, cnt in target_counts.items() if hyp_counts[tok] < cnt]
    else:
        matched = 0
        breathy_token_recall = 1.0 if hyp_tokens else 0.0
        missing_tokens = []

    fail_reasons: list[str] = []
    if not hyp_tokens:
        fail_reasons.append("empty_hypothesis")
    if required_onsets and not onset_preserved and "empty_hypothesis" not in fail_reasons:
        fail_reasons.append(f"clipped_onset:{','.join(missing_onsets)}")
    if required_tails and not tail_preserved and "empty_hypothesis" not in fail_reasons:
        fail_reasons.append(f"swallowed_tail:{','.join(missing_tails)}")
    if breathy_token_recall < min_token_recall and "empty_hypothesis" not in fail_reasons:
        fail_reasons.append(
            f"breathy_token_recall={breathy_token_recall:.4f} < {min_token_recall:.4f} (missing={missing_tokens})"
        )
    if err_info["rate"] > max_error_rate and "empty_hypothesis" not in fail_reasons:
        fail_reasons.append(
            f"{err_info['metric']}={err_info['rate']:.4f} > {max_error_rate:.4f}"
        )

    passed = len(fail_reasons) == 0
    return {
        "case_id": case_id,
        "language": language,
        "target_speech_rms": case.get("target_speech_rms"),
        "reference_text": ref_text,
        "hypothesis_text": hyp_clean,
        "error_metric": err_info["metric"],
        "error_rate": err_info["rate"],
        "edit_distance": err_info["edit_distance"],
        "ref_len": err_info["ref_len"],
        "hyp_len": err_info["hyp_len"],
        "onset_preserved": onset_preserved,
        "missing_onsets": missing_onsets,
        "tail_preserved": tail_preserved,
        "missing_tails": missing_tails,
        "breathy_token_recall": breathy_token_recall,
        "matched_consonant_tokens": matched,
        "total_consonant_tokens": len(required_tokens),
        "missing_tokens": missing_tokens,
        "max_error_rate": max_error_rate,
        "min_token_recall": min_token_recall,
        "hypothesis_tokens_count": len(hyp_tokens),
        "reference_tokens_count": len(ref_tokens),
        "passed": passed,
        "fail_reasons": fail_reasons,
    }


def evaluate_breathy_case(
    case: dict[str, Any],
    hypothesis_text: str,
    min_recall: float | None = None,
) -> dict[str, Any]:
    """Alias for `score_breathy_case`."""
    return score_breathy_case(case, hypothesis_text, min_recall=min_recall)


def split_post_tts_events(
    events: list[dict[str, Any]],
    *,
    burst_end_ts: float | None = None,
    burst_end_pts_ns: int | None = None,
    burst_end_seq: int | None = None,
    delay_ms: float = 0.0,
) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Partition subtitle events into (during_tts_burst, post_tts_release)."""
    during_burst: list[dict[str, Any]] = []
    post_burst: list[dict[str, Any]] = []
    delay_s = max(0.0, float(delay_ms)) / 1000.0
    delay_ns = int(round(max(0.0, float(delay_ms)) * 1_000_000.0))

    for ev in events:
        if not isinstance(ev, dict):
            continue
        placed_post: bool | None = None
        if burst_end_pts_ns is not None and isinstance(ev.get("audio_start_pts_ns"), int):
            pts = int(ev["audio_start_pts_ns"])
            placed_post = pts >= (burst_end_pts_ns + delay_ns) if delay_ns > 0 else pts > burst_end_pts_ns
        elif burst_end_ts is not None:
            ts_val = ev.get("asr_emitted_at")
            if not isinstance(ts_val, (int, float)):
                ts_val = ev.get("received_at")
            if isinstance(ts_val, (int, float)):
                cutoff = float(burst_end_ts) + (delay_s if delay_s > 0 else 0.0)
                placed_post = float(ts_val) >= cutoff if delay_s > 0 else float(ts_val) > cutoff
        elif burst_end_seq is not None and isinstance(ev.get("seq"), int):
            placed_post = int(ev["seq"]) > int(burst_end_seq)

        if placed_post:
            post_burst.append(ev)
        else:
            during_burst.append(ev)

    return during_burst, post_burst


def _aggregate_case_scores(case_results: list[dict[str, Any]]) -> dict[str, Any]:
    total = len(case_results)
    passed_count = sum(1 for r in case_results if r["passed"])
    zh_cases = [r for r in case_results if r["language"] == "zh"]
    en_cases = [r for r in case_results if r["language"] == "en"]
    mixed_cases = [r for r in case_results if r["language"] == "mixed"]

    def weighted_err(items: list[dict[str, Any]]) -> float | None:
        if not items:
            return None
        tot_ref = sum(int(i["ref_len"]) for i in items)
        tot_dist = sum(int(i["edit_distance"]) for i in items)
        return round(tot_dist / max(1, tot_ref), 4)

    onset_rate = round(sum(1 for r in case_results if r["onset_preserved"]) / max(1, total), 4)
    tail_rate = round(sum(1 for r in case_results if r["tail_preserved"]) / max(1, total), 4)
    mean_recall = round(
        sum(float(r["breathy_token_recall"]) for r in case_results) / max(1, total), 4
    )

    return {
        "total_cases": total,
        "passed_cases": passed_count,
        "failed_cases": total - passed_count,
        "zh_cer": weighted_err(zh_cases),
        "en_wer": weighted_err(en_cases),
        "mixed_ter": weighted_err(mixed_cases),
        "overall_error_rate": weighted_err(case_results),
        "onset_retention_rate": onset_rate,
        "tail_retention_rate": tail_rate,
        "mean_breathy_token_recall": mean_recall,
        "passed": total > 0 and passed_count == total,
    }


def build_breathy_comparison(
    baseline_summary: dict[str, Any],
    current_summary: dict[str, Any],
) -> dict[str, Any]:
    base_metrics = baseline_summary.get("summary", baseline_summary)
    curr_metrics = current_summary.get("summary", current_summary)
    keys = (
        "zh_cer",
        "en_wer",
        "mixed_ter",
        "overall_error_rate",
        "onset_retention_rate",
        "tail_retention_rate",
        "mean_breathy_token_recall",
    )
    rows: list[dict[str, Any]] = []
    for key in keys:
        bval = base_metrics.get(key)
        cval = curr_metrics.get(key)
        delta: float | None = None
        if isinstance(bval, (int, float)) and isinstance(cval, (int, float)):
            delta = round(float(cval) - float(bval), 4)
        rows.append({"metric": key, "before": bval, "after": cval, "delta": delta})
    return {"metrics": rows}


def format_breathy_comparison_markdown(result: dict[str, Any]) -> str:
    comp = result.get("comparison")
    if not comp:
        return ""
    lines = [
        "| Metric | Before | After | Delta |",
        "|---|---:|---:|---:|",
    ]
    for row in comp.get("metrics", []):
        b = "-" if row["before"] is None else f"{row['before']}"
        a = "-" if row["after"] is None else f"{row['after']}"
        d = "-" if row["delta"] is None else f"{row['delta']:+.4f}"
        lines.append(f"| `{row['metric']}` | {b} | {a} | {d} |")
    return "\n".join(lines) + "\n"


def score_run_dir(
    run_dir: Path,
    manifest_path: Path | None = None,
    *,
    baseline_summary_path: Path | None = None,
) -> dict[str, Any]:
    snap_path = run_dir / "manifest_snapshot.json"
    if snap_path.is_file():
        snap = json.loads(snap_path.read_text(encoding="utf-8"))
        manifest_obj = snap.get("manifest") or {}
    elif manifest_path is not None and manifest_path.is_file():
        manifest_obj = json.loads(manifest_path.read_text(encoding="utf-8"))
    else:
        raise FileNotFoundError(f"Neither {snap_path} nor {manifest_path} exists")

    cases = eval_pipeline.resolve_manifest_cases(manifest_obj)
    case_results: list[dict[str, Any]] = []
    for case in cases:
        cid = str(case["id"])
        sub_path = run_dir / "cases" / cid / "subtitles.jsonl"
        if not sub_path.is_file():
            rep0 = run_dir / "cases" / f"{cid}__rep0" / "subtitles.jsonl"
            if rep0.is_file():
                sub_path = rep0
        hyp = extract_hypothesis_from_subtitles(sub_path, str(case.get("language", "zh")))
        case_results.append(score_breathy_case(case, hyp))

    summary = _aggregate_case_scores(case_results)
    result: dict[str, Any] = {
        "source": str(run_dir),
        "cases": case_results,
        "summary": summary,
    }
    if baseline_summary_path is not None:
        base_obj = json.loads(baseline_summary_path.read_text(encoding="utf-8"))
        result["comparison"] = build_breathy_comparison(base_obj, result)
    return result


def score_subtitles_file(
    subtitles_path: Path,
    manifest_path: Path,
    *,
    case_id: str | None = None,
    baseline_summary_path: Path | None = None,
) -> dict[str, Any]:
    manifest_obj = json.loads(manifest_path.read_text(encoding="utf-8"))
    cases = eval_pipeline.resolve_manifest_cases(manifest_obj)
    if case_id:
        cases = [c for c in cases if c.get("id") == case_id]
        if not cases:
            raise ValueError(f"Case ID {case_id!r} not found in {manifest_path}")
    elif len(cases) > 1:
        raise ValueError("Multiple cases in manifest; specify --case when scoring a single subtitles.jsonl")

    case = cases[0]
    hyp = extract_hypothesis_from_subtitles(subtitles_path, str(case.get("language", "zh")))
    scored = score_breathy_case(case, hyp)
    result: dict[str, Any] = {
        "source": str(subtitles_path),
        "cases": [scored],
        "summary": _aggregate_case_scores([scored]),
    }
    if baseline_summary_path is not None:
        base_obj = json.loads(baseline_summary_path.read_text(encoding="utf-8"))
        result["comparison"] = build_breathy_comparison(base_obj, result)
    return result


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description="Deterministic scorer for Mozart low-gain breathy-consonant suite"
    )
    p.add_argument("--run-dir", default="", help="eval_pipeline.py output directory")
    p.add_argument("--subtitles", default="", help="Single subtitles.jsonl file to score")
    p.add_argument("--manifest", default=str(DEFAULT_MANIFEST), help="Manifest JSON path")
    p.add_argument("--case", default="", help="Case ID when scoring a single --subtitles file")
    p.add_argument("--baseline-summary", default="", help="Optional baseline JSON summary for Before-vs-After diff")
    p.add_argument("--json", action="store_true", help="Print JSON report to stdout")
    p.add_argument("--out", default="", help="Optional path to write JSON report")
    return p.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    base_path = Path(args.baseline_summary).resolve() if args.baseline_summary else None
    manifest_path = Path(args.manifest).resolve()
    if args.run_dir:
        report = score_run_dir(
            Path(args.run_dir).resolve(),
            manifest_path,
            baseline_summary_path=base_path,
        )
    elif args.subtitles:
        report = score_subtitles_file(
            Path(args.subtitles).resolve(),
            manifest_path,
            case_id=args.case or None,
            baseline_summary_path=base_path,
        )
    else:
        raise SystemExit("Specify either --run-dir or --subtitles")

    if args.out:
        out_path = Path(args.out).resolve()
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

    if args.json:
        print(json.dumps(report, indent=2, ensure_ascii=False))
    else:
        s = report["summary"]
        print(
            f"Breathy Suite: {s['passed_cases']}/{s['total_cases']} passed | "
            f"onset={s['onset_retention_rate']} tail={s['tail_retention_rate']} "
            f"recall={s['mean_breathy_token_recall']} err={s['overall_error_rate']}"
        )
        if report.get("comparison"):
            print(format_breathy_comparison_markdown(report), end="")

    return 0 if report["summary"]["passed"] else 1


if __name__ == "__main__":
    sys.exit(main())
