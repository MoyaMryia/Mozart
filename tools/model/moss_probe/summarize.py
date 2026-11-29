#!/usr/bin/env python3
"""Summarize a completed full-stream measurement (decimal GB, pauses excluded from core RTF)."""
import argparse
import csv
import json
import statistics
from pathlib import Path


def summarize(prefix, requests):
    with open(prefix + '.log') as log:
        chunks = [json.loads(line) for line in log if line.startswith('{')]
    with open(prefix + '.csv') as f:
        samples = [(float(r['monotonic_s']), int(r['rss_kib']), int(r['hwm_kib'])) for r in csv.DictReader(f)]
    with requests.open() as f:
        count = sum(1 for _ in f)
    if [c['chunk'] for c in chunks] != list(range(1, count + 1)) or count < 2:
        raise ValueError(f'incomplete stream: {len(chunks)} completed chunks / {count} input chunks')
    steady = [(t, v) for t, v, _ in samples if chunks[0]['end'] <= t <= chunks[-1]['end']]
    if len(steady) < 2:
        raise ValueError('no steady-state sampling window')
    ts, rss = zip(*steady, strict=True)
    median = statistics.median(rss)
    duration = sum(c['frames'] for c in chunks) / 12.5
    rtf = sum(c['wall'] for c in chunks[1:]) / (duration - chunks[0]['frames'] / 12.5)
    swing = (max(rss) - min(rss)) / median
    peak = max(hwm for _, _, hwm in samples) * 1024
    summary = dict(chunks=count, samples=len(samples), audio_s=duration, core_rtf=rtf,
                   peak_bytes=peak, steady_kib=[min(rss), median, max(rss)], swing_pct=100 * swing,
                   slope_kib_min=60 * statistics.linear_regression(ts, rss).slope,
                   elapsed_rtf=(chunks[-1]['end'] - chunks[0]['end']) / (duration - chunks[0]['frames'] / 12.5))
    summary['gates'] = dict(duration=duration >= 180, peak=peak <= 2_000_000_000, swing=swing <= 0.10, rtf=rtf <= 0.5)
    return summary, samples


def draw(samples, path):
    # One vertex per original 0.5 s observation. Use fixed axes so the 2 GB ceiling is visible.
    t0, t1 = samples[0][0], samples[-1][0]
    ymax = max(2.2, max(v for _, v, _ in samples) * 1024 / 1e9)
    def y(gb):
        return 245 - gb / ymax * 220
    pts = ' '.join(f'{48+(t-t0)/(t1-t0)*720:.2f},{y(v*1024/1e9):.2f}' for t, v, _ in samples)
    path.write_text(f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 810 280">'
                    f'<rect width="100%" height="100%" fill="white"/><g font-family="sans-serif" font-size="13">'
                    f'<text x="8" y="20">RSS (GB)</text><text x="36" y="265">0</text>'
                    f'<text x="680" y="265">{t1-t0:.1f} s</text><path d="M48 25 V245 H768" stroke="black" fill="none"/>'
                    f'<path d="M48 {y(2):.2f} H768" stroke="red" stroke-dasharray="5 4"/><text x="10" y="{y(2):.2f}">2.0</text>'
                    f'<polyline points="{pts}" fill="none" stroke="#2166ac" stroke-width="1.5"/></g></svg>\n')


if __name__ == '__main__':
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument('prefix')
    ap.add_argument('requests', type=Path)
    ap.add_argument('--svg', type=Path)
    args = ap.parse_args()
    result, samples = summarize(args.prefix, args.requests)
    print(json.dumps(result, indent=2))
    if args.svg:
        draw(samples, args.svg)
    raise SystemExit(0 if all(result['gates'].values()) else 1)
