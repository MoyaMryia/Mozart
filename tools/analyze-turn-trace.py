#!/usr/bin/env python3
"""切句取证离线评测：把 ASR 切点对回音频，评估「换气谷软切」判据。

用途：不改产品代码、不占板端，判定「提前软切」方案是否成立——即在 10 s 硬上限
之前，中文语流里是否真的存在可用的换气谷。输入是 mozart-asr 的
`MOZART_ASR_TURN_TRACE` 产物（每句一行 JSONL）与该轮回放的原始音频。

用法：tools/analyze-turn-trace.py <trace.jsonl> <speech.wav>

对齐方法：trace 的 `frames` 是连续 20 ms 帧计数，累计即 ASR 侧样本边界；但 pre 在
回放前会先送一段静音，两侧存在固定偏移。脚本用每句 `trailing_silence`（切点前静音
帧数）在音频上反向匹配来估计偏移，并用 `cut_rms` 的相关系数校验对齐质量
（r < 0.9 视为未对齐，此时任何谷统计都不可信）。
"""

import argparse
import json
import math
import sys
import wave

import numpy as np

HOP = 320  # 20 ms @16 kHz
SAMPLE_RATE = 16000
QUIET_RATIO = 0.25  # 静音判定：低于语音参考 RMS 的该比例
MAX_QUIET_RUN = 60  # 静音游程上限（帧），超出按 60 计
ALIGN_SPAN = 700  # 偏移搜索范围（帧）


def load_frame_rms(path: str) -> np.ndarray:
    with wave.open(path) as fmt:
        rate = fmt.getframerate()
        channels = fmt.getnchannels()
        if rate < SAMPLE_RATE or rate % SAMPLE_RATE != 0:
            raise ValueError(f"不支持的采样率 {rate} Hz（需为 {SAMPLE_RATE} Hz 的整数倍）")
        raw = np.frombuffer(fmt.readframes(fmt.getnframes()), dtype="<i2")
    pcm = raw.astype(np.float32).reshape(-1, channels).mean(axis=1) / 32768.0
    factor = rate // SAMPLE_RATE
    if factor > 1:
        usable = len(pcm) // factor * factor
        pcm = pcm[:usable].reshape(-1, factor).mean(axis=1)
    frames = len(pcm) // HOP
    return np.sqrt((pcm[: frames * HOP].reshape(frames, HOP) ** 2).mean(axis=1))


def load_segments(path: str) -> list[dict]:
    with open(path, encoding="utf-8") as fh:
        rows = [json.loads(line) for line in fh if line.strip()]
    segments, start = [], 0
    for row in rows:
        segments.append(
            {
                "lo": start,
                "hi": start + row["frames"],
                "reason": row["reason"],
                "speech_rms": row["speech_rms"],
                "trailing_silence": row["trailing_silence"],
                "cut_rms": row.get("cut_rms"),
            }
        )
        start += row["frames"]
    return segments


def quiet_run_before(rms: np.ndarray, index: int, reference: float) -> int:
    count = 0
    while (
        index - count - 1 >= 0
        and count < MAX_QUIET_RUN
        and rms[index - count - 1] < QUIET_RATIO * reference
    ):
        count += 1
    return count


def estimate_offset(rms: np.ndarray, segments: list[dict]) -> tuple[int, float | None]:
    """用 trailing_silence 游程匹配估计偏移，返回（偏移帧数，平均游程误差）。"""
    best_offset, best_error = 0, None
    for offset in range(-ALIGN_SPAN, ALIGN_SPAN + 1):
        error, counted = 0, 0
        for seg in segments:
            index = seg["hi"] + offset
            reference = seg["speech_rms"]
            if reference <= 0 or not 0 <= index < len(rms):
                continue
            expected = min(seg["trailing_silence"], MAX_QUIET_RUN)
            error += abs(quiet_run_before(rms, index, reference) - expected)
            counted += 1
        if counted < len(segments) * 0.8:
            continue
        mean_error = error / counted
        if best_error is None or mean_error < best_error:
            best_offset, best_error = offset, mean_error
    return best_offset, best_error


def alignment_correlation(rms: np.ndarray, segments: list[dict], offset: int) -> tuple[float, int]:
    """对齐校验：trace 记录的切点 RMS 与音频复算值应高度相关。"""
    traced, measured = [], []
    for seg in segments:
        index = seg["hi"] + offset - 1
        if seg["cut_rms"] is not None and 0 <= index < len(rms):
            traced.append(seg["cut_rms"])
            measured.append(float(rms[index]))
    if len(traced) < 5:
        return 0.0, len(traced)
    return float(np.corrcoef(traced, measured)[0][1]), len(traced)


def first_valley(
    rms: np.ndarray,
    lo: int,
    hi: int,
    speech_rms: float,
    dip_ratio: float,
    rebound_frames: int,
    hold_frames: int,
    min_offset_frames: int = 400,
) -> int | None:
    """严格换气谷：绝对低 + 相对前 1 s 凹陷 + 谷后回升，且连续 hold 帧保持低。"""
    start = max(1, min(lo + min_offset_frames, max(lo, hi - hold_frames - 1)))
    end = min(hi, len(rms) - hold_frames - rebound_frames + 1)
    for index in range(start, end):
        if any(rms[index + j] >= dip_ratio * speech_rms for j in range(hold_frames)):
            continue
        reference = float(np.median(rms[max(0, index - 50) : index]))
        if reference <= 0 or rms[index] >= dip_ratio * reference:
            continue
        after_window = rms[index + hold_frames : index + hold_frames + rebound_frames]
        if after_window.size == 0:
            continue
        after = float(after_window.max())
        if after < 1.5 * max(float(rms[index]), 1e-9):
            continue
        return index
    return None


def main() -> int:
    parser = argparse.ArgumentParser(description="切句取证离线评测（换气谷判据）")
    parser.add_argument("trace", help="MOZART_ASR_TURN_TRACE 产物（JSONL）")
    parser.add_argument("audio", help="同一轮回放的原始音频（WAV）")
    args = parser.parse_args()

    rms = load_frame_rms(args.audio)
    segments = load_segments(args.trace)
    if not segments:
        print("trace 为空，没有可分析的切句记录。", file=sys.stderr)
        return 1
    offset, offset_error = estimate_offset(rms, segments)
    if offset_error is None:
        print("偏移估计失败：音频与 trace 重叠段不足。", file=sys.stderr)
        return 1
    correlation, points = alignment_correlation(rms, segments, offset)
    print(
        f"音频 {len(rms)} 帧（{len(rms) * 0.02:.0f} s），trace 累计 {segments[-1]['hi']} 帧，"
        f"偏移 {offset} 帧（游程误差 {offset_error:.2f}）"
    )
    print(f"对齐校验：cut_rms 相关 r={correlation:.3f}（{points} 点）")
    if math.isnan(correlation) or correlation < 0.9:
        print("对齐未通过：谷统计不可信，先用同一份音频与 trace 重跑回放。", file=sys.stderr)
        return 1

    forced = [seg for seg in segments if seg["reason"] == "st_force"]
    print(f"st_force 段 {len(forced)} 个（占比 {len(forced) / len(segments):.0%}）")
    if not forced:
        return 0
    for dip_ratio, rebound, hold in ((0.25, 8, 4), (0.25, 12, 6), (0.15, 8, 4), (0.35, 8, 4)):
        hits = []
        for seg in forced:
            if seg["speech_rms"] <= 0:
                continue
            index = first_valley(
                rms, seg["lo"] + offset, seg["hi"] + offset, seg["speech_rms"], dip_ratio, rebound, hold
            )
            if index is not None:
                hits.append((index - (seg["lo"] + offset)) * 0.02)
        if not hits:
            print(f"  dip<{dip_ratio} 回升{rebound}帧 保持{hold}帧：0/{len(forced)}")
            continue
        print(
            f"  dip<{dip_ratio} 回升{rebound}帧 保持{hold}帧：{len(hits)}/{len(forced)}"
            f"（{len(hits) / len(forced):.0%}）命中时刻 p10/p50/p90 = "
            f"{np.percentile(hits, 10):.2f}/{np.median(hits):.2f}/{np.percentile(hits, 90):.2f} s"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
